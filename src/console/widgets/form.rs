//! A scrollable form: fields one under another, one of them focused.
//! Tab and S-Tab, or Up and Down, move the focus; PageUp and PageDown
//! jump by a page; a text field takes the readline keys of
//! `handle_input_key`; Space toggles; Left and Right choose. A dropdown
//! opens its list on Space. A text field with completions offers them on
//! `C-n`/`C-p`, as vim's insert mode does: each press puts the next one
//! in.

use std::path::{Path, PathBuf};

use tui_input::{Input, InputRequest};
use unicode_width::UnicodeWidthStr;

use crate::console::theme::{BlockStyle, Theme};
use crate::console::widgets::{
  is_dir,
  list::ListState,
  split_path,
  text_input::{
    cursor_at_column, handle_input_key, paste_line, render_text_field,
    snap_cursor,
  },
};
use crate::spec::HIDDEN_VALUE;
use crate::term::{
  Grid,
  grid::{Pos, Rect},
  key::{Key, KeyCode, KeyMods},
  mouse::{MouseButton, MouseEvent, MouseEventKind},
  style::Style,
};

pub struct Form {
  pub fields: Vec<Field>,
  focus: usize,
  label_width: u16,
  /// First visible row index.
  top: usize,
  /// Keep the focused row in view on draw; cleared by wheel/bar scroll.
  follow: bool,
  /// Viewport height as last drawn, for PageUp/PageDown and bar clicks.
  view_height: u16,
  /// Viewport area as last drawn, for mouse wheel hit-testing.
  view_area: Rect,
  /// Scrollbar track as last drawn, when the form overflows.
  scrollbar: Option<Rect>,
  /// Total visible rows as last drawn, for bar clicks.
  drawn_rows: usize,
  /// What was drawn where, for clicks; later entries are on top.
  hits: Vec<(Rect, Spot)>,
  popup: Option<Popup>,
  /// A dropdown's open list: the field, and the cursor over its options.
  list: Option<(usize, ListState)>,
  /// `C-x` was pressed, and `C-e` next opens the editor.
  ctrl_x: bool,
}

/// One visible line of the form: its leading field, and the range in
/// `Form::fields` that may contain inline fields sharing the line.
#[derive(Clone, Copy)]
struct VisualRow {
  lead: usize,
  end: usize,
}

pub struct Field {
  /// What the owner knows it by.
  pub id: String,
  pub label: String,
  pub kind: FieldKind,
  /// Dim text after the value; after a section's title, what is in it.
  pub hint: Option<String>,
  /// Left out by its owner, as an input the choice before it takes none.
  pub hidden: bool,
  /// Drawn after the field before it, on its row and without a label.
  pub inline: bool,
  /// Why the value is refused; drawn in place of the hint.
  pub error: Option<String>,
  /// The value comes from elsewhere, and is drawn dim: until the user
  /// gives the field one of its own.
  pub inherited: bool,
  /// The user gave it a value, be it the one it had.
  pub touched: bool,
  /// Of a text `NAME=value`, only the name is drawn, and the text takes no
  /// keys, until Space or a click shows the value.
  pub masked: bool,
}

pub enum FieldKind {
  Text {
    input: Input,
    /// Horizontal visual-column offset, kept across renders so cursor
    /// movement inside the visible window does not shift the text.
    scroll: usize,
    /// Dim text shown while the field is empty.
    placeholder: String,
    /// The value the field stands for while what is typed leads up to it.
    suggestion: Option<String>,
    complete: Completion,
  },
  Toggle(bool),
  /// Options to choose one of: all in sight, or in a list that opens
  /// under it.
  Choice {
    options: Vec<String>,
    selected: usize,
    dropdown: bool,
  },
  /// A non-focusable horizontal rule separating groups of fields.
  Divider,
}

#[derive(Clone)]
pub enum Completion {
  None,
  /// Directories, relative to this one unless typed absolute.
  Dirs(PathBuf),
  /// Any of these, for the word at the cursor.
  Words(Vec<String>),
}

struct Popup {
  field: usize,
  candidates: Vec<String>,
  index: usize,
  /// Where the word being completed starts, in chars.
  start: usize,
  /// Where the current candidate ends, before snapping the caret.
  end: usize,
}

#[derive(Clone, Copy)]
enum Spot {
  /// A field's row: a click focuses it, and flips a toggle or section.
  Row(usize),
  /// A text field's value, starting at the rect's left.
  Text(usize),
  /// An option of a choice.
  Option(usize, usize),
  /// A dropdown's box: a click opens its list.
  Dropdown(usize),
}

/// What a key did to the form.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FormEvent {
  Submit,
  Cancel,
  /// Edit the focused text field in the user's editor, back to
  /// `edited`.
  Edit,
  /// Nothing for the owner to do.
  Keep,
}

impl Field {
  pub fn text(id: &str, label: &str, value: &str) -> Field {
    Field {
      id: id.to_string(),
      label: label.to_string(),
      kind: FieldKind::Text {
        input: Input::new(value.to_string()),
        scroll: 0,
        placeholder: String::new(),
        suggestion: None,
        complete: Completion::None,
      },
      hint: None,
      hidden: false,
      inline: false,
      error: None,
      inherited: false,
      touched: false,
      masked: false,
    }
  }

  pub fn toggle(id: &str, label: &str, on: bool) -> Field {
    Field {
      kind: FieldKind::Toggle(on),
      ..Field::text(id, label, "")
    }
  }

  pub fn choice(
    id: &str,
    label: &str,
    options: &[&str],
    selected: usize,
  ) -> Field {
    Field {
      kind: FieldKind::Choice {
        options: options.iter().map(|o| o.to_string()).collect(),
        selected,
        dropdown: false,
      },
      ..Field::text(id, label, "")
    }
  }

  pub fn select(
    id: &str,
    label: &str,
    options: Vec<String>,
    selected: usize,
  ) -> Field {
    Field {
      kind: FieldKind::Choice {
        options,
        selected,
        dropdown: true,
      },
      ..Field::text(id, label, "")
    }
  }

  pub fn divider() -> Field {
    Field {
      kind: FieldKind::Divider,
      ..Field::text("", "", "")
    }
  }

  pub fn placeholder(mut self, text: &str) -> Field {
    self.set_placeholder(text);
    self
  }

  /// Takes a value the user gave.
  pub fn touch(&mut self) {
    self.touched = true;
    self.inherited = false;
    self.error = None;
  }

  pub fn set_text(&mut self, text: &str) {
    if let FieldKind::Text { input, scroll, .. } = &mut self.kind {
      *input = Input::new(text.to_string());
      *scroll = 0;
    }
  }

  pub fn set_on(&mut self, value: bool) {
    if let FieldKind::Toggle(on) = &mut self.kind {
      *on = value;
    }
  }

  /// Chooses an option, one more when it is not among them.
  pub fn select_option(&mut self, option: &str) {
    if let FieldKind::Choice {
      options, selected, ..
    } = &mut self.kind
    {
      let at = options.iter().position(|o| o == option);
      *selected = at.unwrap_or_else(|| {
        options.push(option.to_string());
        options.len() - 1
      });
    }
  }

  pub fn set_suggestion(&mut self, text: Option<String>) {
    if let FieldKind::Text { suggestion, .. } = &mut self.kind {
      *suggestion = text;
    }
  }

  pub fn set_placeholder(&mut self, text: &str) {
    if let FieldKind::Text { placeholder, .. } = &mut self.kind {
      *placeholder = text.to_string();
    }
  }

  pub fn complete(mut self, completion: Completion) -> Field {
    if let FieldKind::Text { complete, .. } = &mut self.kind {
      *complete = completion;
    }
    self
  }

  pub fn hint(mut self, hint: &str) -> Field {
    self.hint = Some(hint.to_string());
    self
  }

  pub fn inline(mut self) -> Field {
    self.inline = true;
    self
  }

  pub fn value(&self) -> &str {
    match &self.kind {
      FieldKind::Text { input, .. } => input.value(),
      FieldKind::Choice {
        options, selected, ..
      } => &options[*selected],
      FieldKind::Toggle(_) | FieldKind::Divider => "",
    }
  }

  /// What is drawn in place of a text whose value is not shown.
  pub fn mask(&self) -> Option<String> {
    let (name, _) = self.value().split_once('=').filter(|_| self.masked)?;
    Some(format!("{name}={HIDDEN_VALUE}"))
  }

  /// The option chosen, of a choice.
  pub fn selected(&self) -> usize {
    match &self.kind {
      FieldKind::Choice { selected, .. } => *selected,
      FieldKind::Text { .. } | FieldKind::Toggle(_) | FieldKind::Divider => 0,
    }
  }

  /// Gives a choice other options, keeping the chosen one when it is
  /// among them and taking `fallback` otherwise.
  pub fn set_options(&mut self, new: &[&str], fallback: usize) {
    if let FieldKind::Choice {
      options, selected, ..
    } = &mut self.kind
    {
      let current = options[*selected].clone();
      *selected = new.iter().position(|o| *o == current).unwrap_or(fallback);
      *options = new.iter().map(|o| o.to_string()).collect();
    }
  }

  pub fn on(&self) -> bool {
    match &self.kind {
      FieldKind::Toggle(on) => *on,
      FieldKind::Text { .. }
      | FieldKind::Choice { .. }
      | FieldKind::Divider => false,
    }
  }
}

impl Form {
  pub fn new(fields: Vec<Field>) -> Form {
    let label_width = fields
      .iter()
      .filter(|field| {
        !field.inline && !matches!(field.kind, FieldKind::Divider)
      })
      .map(|field| field.label.width() as u16)
      .max()
      .unwrap_or(0);
    let mut form = Form {
      fields,
      focus: 0,
      label_width,
      top: 0,
      follow: true,
      view_height: 0,
      view_area: Rect::default(),
      scrollbar: None,
      drawn_rows: 0,
      hits: Vec::new(),
      popup: None,
      list: None,
      ctrl_x: false,
    };
    form.settle_focus();
    form
  }

  pub fn field(&self, id: &str) -> Option<&Field> {
    self.fields.iter().find(|field| field.id == id)
  }

  pub fn field_mut(&mut self, id: &str) -> Option<&mut Field> {
    self.fields.iter_mut().find(|field| field.id == id)
  }

  pub fn focused(&self) -> Option<&Field> {
    self.fields.get(self.focus)
  }

  /// Whether a field is drawn: not hidden, and an inline field only with
  /// the one it follows.
  pub fn shown(&self, index: usize) -> bool {
    let field = &self.fields[index];
    if field.hidden {
      return false;
    }
    if field.inline {
      return self.fields[..index]
        .iter()
        .rposition(|f| !f.inline)
        .is_some_and(|anchor| self.shown(anchor));
    }
    true
  }

  fn focusable(&self, index: usize) -> bool {
    !matches!(self.fields[index].kind, FieldKind::Divider) && self.shown(index)
  }

  /// Focuses a field and scrolls it into view.
  pub fn focus(&mut self, id: &str) {
    let Some(index) = self.fields.iter().position(|field| field.id == id)
    else {
      return;
    };
    if !self.focusable(index) {
      return;
    }
    self.focus = index;
    self.follow = true;
    self.popup = None;
    self.list = None;
  }

  /// Brings the focused field back into view on the next draw.
  pub fn reveal_focus(&mut self) {
    self.follow = true;
  }

  /// Moves the viewport without moving the focus.
  pub fn scroll_by(&mut self, delta: isize) {
    self.top = self.top.saturating_add_signed(delta);
    self.follow = false;
  }

  /// First visible row index, as last drawn or scrolled.
  #[cfg(test)]
  pub fn scroll_top(&self) -> usize {
    self.top
  }

  /// Visible visual rows: each non-inline shown field with the range that
  /// may hold inline fields sharing its row.
  fn visible_rows(&self) -> Vec<VisualRow> {
    let mut rows = Vec::new();
    let mut i = 0;
    while i < self.fields.len() {
      let mut end = i + 1;
      while end < self.fields.len() && self.fields[end].inline {
        end += 1;
      }
      if !self.fields[i].inline && self.shown(i) {
        rows.push(VisualRow { lead: i, end });
      }
      i = end;
    }
    rows
  }

  /// Adds a field right after the one with `after`'s id.
  pub fn insert_after(&mut self, after: &str, field: Field) {
    let index = self
      .fields
      .iter()
      .rposition(|f| f.id == after || f.id.starts_with(&format!("{after}.")))
      .map_or(self.fields.len(), |i| i + 1);
    self.fields.insert(index, field);
    let popup = self.popup.as_mut().map(|popup| &mut popup.field);
    let list = self.list.as_mut().map(|(field, _)| field);
    let held = [Some(&mut self.focus), popup, list];
    for at in held.into_iter().flatten().filter(|at| index <= **at) {
      *at += 1;
    }
  }

  /// Takes the fields away that `gone` names, the focus to the one after.
  pub fn remove_fields(&mut self, gone: impl Fn(&Field) -> bool) {
    let before = self.fields[..self.focus].iter();
    self.focus -= before.filter(|field| gone(field)).count();
    self.fields.retain(|field| !gone(field));
    self.close_lists();
  }

  /// Closes the completions and an open list.
  pub fn close_lists(&mut self) {
    self.popup = None;
    self.list = None;
  }

  /// The rows the visible fields take.
  pub fn height(&self) -> u16 {
    (0..self.fields.len())
      .filter(|&i| !self.fields[i].inline && self.shown(i))
      .count() as u16
  }

  /// Moves the focus off a field that is no longer focusable.
  fn settle_focus(&mut self) {
    if self.focus >= self.fields.len() || !self.focusable(self.focus) {
      self.move_focus(1);
    }
  }

  fn move_focus(&mut self, delta: isize) {
    self.popup = None;
    self.list = None;
    let len = self.fields.len() as isize;
    if len == 0 {
      return;
    }
    let mut index = self.focus as isize;
    for _ in 0..len {
      index = (index + delta).rem_euclid(len);
      if self.focusable(index as usize) {
        self.focus = index as usize;
        self.follow = true;
        return;
      }
    }
  }

  /// Moves focus by `delta` visual rows without wrapping.
  fn page_focus(&mut self, delta: isize) {
    self.popup = None;
    self.list = None;
    self.settle_focus();
    let rows = self.visible_rows();
    if rows.is_empty() {
      return;
    }
    let current = rows
      .iter()
      .position(|row| (row.lead..row.end).contains(&self.focus))
      .unwrap_or(0);
    let target = current.saturating_add_signed(delta).min(rows.len() - 1);
    let step: isize = if delta >= 0 { 1 } else { -1 };
    let pick =
      |row: VisualRow| (row.lead..row.end).find(|&index| self.focusable(index));
    let mut at = target;
    let chosen = loop {
      if let Some(index) = pick(rows[at]) {
        break Some(index);
      }
      let next = at.saturating_add_signed(step);
      if next == at || next >= rows.len() {
        break None;
      }
      at = next;
    }
    .or_else(|| {
      let mut at = target;
      loop {
        if let Some(index) = pick(rows[at]) {
          break Some(index);
        }
        let next = at.saturating_add_signed(-step);
        if next == at || next >= rows.len() {
          break None;
        }
        at = next;
      }
    });
    if let Some(index) = chosen {
      self.focus = index;
      self.follow = true;
    }
  }

  pub fn handle_key(&mut self, key: &Key) -> FormEvent {
    if let Some(event) = self.list_key(key) {
      return event;
    }
    if let Some(event) = self.popup_key(key) {
      return event;
    }
    let ctrl_x = std::mem::take(&mut self.ctrl_x);
    match (key.code, key.mods) {
      (KeyCode::Char('x'), KeyMods::CONTROL) => {
        self.ctrl_x = true;
        return FormEvent::Keep;
      }
      (KeyCode::Char('e'), KeyMods::CONTROL) if ctrl_x => {
        return self.begin_edit();
      }
      (KeyCode::Char('e'), KeyMods::ALT | KeyMods::META) => {
        return self.begin_edit();
      }
      (KeyCode::Esc, KeyMods::NONE) => return FormEvent::Cancel,
      (KeyCode::Enter, KeyMods::NONE) => return FormEvent::Submit,
      (KeyCode::Tab, KeyMods::NONE) | (KeyCode::Down, KeyMods::NONE) => {
        self.move_focus(1);
        return FormEvent::Keep;
      }
      (KeyCode::Tab, KeyMods::SHIFT) | (KeyCode::Up, KeyMods::NONE) => {
        self.move_focus(-1);
        return FormEvent::Keep;
      }
      (KeyCode::PageUp, KeyMods::NONE) => {
        let page = self.view_height.max(1) as isize;
        self.page_focus(-page);
        return FormEvent::Keep;
      }
      (KeyCode::PageDown, KeyMods::NONE) => {
        let page = self.view_height.max(1) as isize;
        self.page_focus(page);
        return FormEvent::Keep;
      }
      _ => (),
    }
    self.settle_focus();
    let focus = self.focus;
    let Some(field) = self.fields.get_mut(focus) else {
      return FormEvent::Keep;
    };
    if field.mask().is_some() {
      if (key.code, key.mods) == (KeyCode::Char(' '), KeyMods::NONE) {
        field.masked = false;
        self.follow = true;
      }
      return FormEvent::Keep;
    }
    match (&mut field.kind, key.code, key.mods) {
      (
        FieldKind::Text { .. },
        KeyCode::Char(c @ ('n' | 'p')),
        KeyMods::CONTROL,
      ) => {
        self.follow = true;
        self.open_popup(c == 'n');
      }
      (FieldKind::Text { input, .. }, ..) => {
        if let Some(changed) = handle_input_key(input, key) {
          field.error = None;
          if changed {
            field.touch();
          }
          self.follow = true;
        }
      }
      (FieldKind::Toggle(on), KeyCode::Char(' '), KeyMods::NONE) => {
        *on = !*on;
        field.touch();
        self.follow = true;
      }
      (
        FieldKind::Choice {
          options,
          selected,
          dropdown,
        },
        code,
        KeyMods::NONE,
      ) => {
        let len = options.len();
        match code {
          KeyCode::Char(' ') if *dropdown => {
            self.list = Some((focus, open_list(len, *selected)));
            self.follow = true;
          }
          KeyCode::Left | KeyCode::Char('h') => {
            *selected = (*selected + len - 1) % len;
            field.touch();
            self.follow = true;
          }
          KeyCode::Right | KeyCode::Char('l') | KeyCode::Char(' ') => {
            *selected = (*selected + 1) % len;
            field.touch();
            self.follow = true;
          }
          _ => (),
        }
      }
      _ => (),
    }
    FormEvent::Keep
  }

  /// Asks for the focused text field to go out to the editor, unless
  /// its value is hidden; `edited` takes it back.
  fn begin_edit(&mut self) -> FormEvent {
    self.settle_focus();
    let Some(field) = self.fields.get(self.focus) else {
      return FormEvent::Keep;
    };
    if !matches!(field.kind, FieldKind::Text { .. }) || field.mask().is_some() {
      return FormEvent::Keep;
    }
    self.popup = None;
    FormEvent::Edit
  }

  /// What the focused field is called: its label, or the label of the
  /// row it is on or under.
  pub fn focused_label(&self) -> &str {
    let end = self.fields.len().min(self.focus + 1);
    self.fields[..end]
      .iter()
      .rev()
      .map(|field| field.label.as_str())
      .find(|label| !label.trim().is_empty())
      .unwrap_or("")
  }

  /// The text the focused field came back from the editor with, on one
  /// line: a `\` that continues a line joins it with the next, as the
  /// shell does, and other line breaks are spaces, as a paste puts them.
  /// The same text leaves the field as it was.
  pub fn edited(&mut self, text: &str) {
    let Some(field) = self.fields.get_mut(self.focus) else {
      return;
    };
    let mut line = Input::default();
    paste_line(&mut line, &join_continued_lines(text));
    if field.value() != line.value() {
      field.set_text(line.value());
      field.touch();
      self.popup = None;
      self.follow = true;
    }
  }

  /// Keys while a dropdown's list is open: the list's, and `j`/`k`,
  /// move; Enter or Space takes the option, Esc closes it. Any other key
  /// closes it and goes on as usual.
  fn list_key(&mut self, key: &Key) -> Option<FormEvent> {
    let (field, list) = self.list.as_mut()?;
    let take = match (key.code, key.mods) {
      (KeyCode::Enter | KeyCode::Char(' '), KeyMods::NONE) => list.selected(),
      (KeyCode::Esc, KeyMods::NONE) => None,
      _ if list.handle_vi_key(key) => return Some(FormEvent::Keep),
      _ => {
        self.list = None;
        return None;
      }
    };
    let field = *field;
    self.list = None;
    self.choose(field, take);
    Some(FormEvent::Keep)
  }

  /// Takes an option of a choice, if any.
  fn choose(&mut self, field: usize, option: Option<usize>) {
    let field = &mut self.fields[field];
    if let (Some(option), FieldKind::Choice { selected, .. }) =
      (option, &mut field.kind)
    {
      *selected = option;
      field.touch();
    }
  }

  /// Keys while completions are shown: `C-n`/`C-p` go on, `C-y` keeps
  /// the one put in, `C-e` and Esc put back what was typed.
  fn popup_key(&mut self, key: &Key) -> Option<FormEvent> {
    let popup = self.popup.as_mut()?;
    match (key.code, key.mods) {
      (KeyCode::Char('n'), KeyMods::CONTROL) => {
        popup.index = (popup.index + 1) % popup.candidates.len();
      }
      (KeyCode::Char('p'), KeyMods::CONTROL) => {
        let len = popup.candidates.len();
        popup.index = (popup.index + len - 1) % len;
      }
      (KeyCode::Char('y'), KeyMods::CONTROL) => {
        self.popup = None;
        return Some(FormEvent::Keep);
      }
      (KeyCode::Esc, KeyMods::NONE)
      | (KeyCode::Char('e'), KeyMods::CONTROL) => {
        // The first candidate is what was typed.
        popup.index = 0;
        let mut popup = self.popup.take()?;
        self.put_candidate(&mut popup);
        return Some(FormEvent::Keep);
      }
      _ => {
        self.popup = None;
        return None;
      }
    }
    let mut popup = self.popup.take()?;
    self.put_candidate(&mut popup);
    self.popup = Some(popup);
    Some(FormEvent::Keep)
  }

  fn open_popup(&mut self, forward: bool) {
    let Some(field) = self.fields.get(self.focus) else {
      return;
    };
    let FieldKind::Text {
      input, complete, ..
    } = &field.kind
    else {
      return;
    };
    let value: Vec<char> = input.value().chars().collect();
    let cursor = input.cursor().min(value.len());
    let (start, candidates) = match complete {
      Completion::None => return,
      Completion::Words(words) => {
        let start = value[..cursor]
          .iter()
          .rposition(|c| c.is_whitespace() || *c == ',')
          .map_or(0, |i| i + 1);
        let word: String = value[start..cursor].iter().collect();
        let typed = value[..start].iter().collect::<String>();
        let mut found: Vec<String> = words
          .iter()
          .filter(|w| {
            w.starts_with(&word) && !typed.split_whitespace().any(|t| t == *w)
          })
          .cloned()
          .collect();
        found.sort();
        (start, found)
      }
      Completion::Dirs(base) => {
        let typed: String = value[..cursor].iter().collect();
        (0, dir_candidates(base, &typed))
      }
    };
    if candidates.is_empty() {
      return;
    }
    let typed: String = value[start..cursor].iter().collect();
    let mut all = vec![typed];
    all.extend(candidates);
    let mut popup = Popup {
      field: self.focus,
      index: if forward { 1 } else { all.len() - 1 },
      candidates: all,
      start,
      end: cursor,
    };
    self.put_candidate(&mut popup);
    self.popup = Some(popup);
  }

  /// Puts the current candidate in place of the word being completed, as
  /// far as the cursor: what follows it stays, as in vim.
  fn put_candidate(&mut self, popup: &mut Popup) {
    let Some(field) = self.fields.get_mut(popup.field) else {
      return;
    };
    let FieldKind::Text { input, .. } = &mut field.kind else {
      return;
    };
    let value: Vec<char> = input.value().chars().collect();
    let (Some(before), Some(after)) =
      (value.get(..popup.start), value.get(popup.end..))
    else {
      return;
    };
    let before: String = before.iter().collect();
    let after: String = after.iter().collect();
    let candidate = &popup.candidates[popup.index];
    let new = format!("{before}{candidate}{after}");
    popup.end = popup.start + candidate.chars().count();
    *input = Input::new(new).with_cursor(popup.end);
    snap_cursor(input, true);
    field.touch();
  }

  /// Text pasted into the focused text field, on one line.
  pub fn paste(&mut self, text: &str) {
    self.settle_focus();
    let Some(field) = self.fields.get_mut(self.focus) else {
      return;
    };
    if field.mask().is_some() {
      return;
    }
    if let FieldKind::Text { input, .. } = &mut field.kind
      && paste_line(input, text)
    {
      field.touch();
      self.popup = None;
      self.follow = true;
    }
  }

  /// A click focuses a field; on a toggle or choice it acts. The wheel
  /// scrolls the form without moving the focus.
  pub fn handle_mouse(&mut self, mouse: &MouseEvent) {
    let (x, y) = (mouse.x as u16, mouse.y as u16);
    match mouse.kind {
      MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
        if let Some((_, list)) = &mut self.list
          && list.area().contains(x, y)
        {
          list.handle_mouse(mouse);
          return;
        }
        if self.view_area.contains(x, y) {
          self.close_lists();
          let delta = if mouse.kind == MouseEventKind::ScrollDown {
            3
          } else {
            -3
          };
          self.scroll_by(delta);
        }
        return;
      }
      MouseEventKind::Down(MouseButton::Left) => (),
      _ => return,
    }
    // An open list is drawn over the fields.
    let list = self.list.take();
    if let Some((field, list)) = &list
      && let Some(row) = list.row_at(x, y)
    {
      self.choose(*field, Some(row.index));
      return;
    }
    if let Some(bar) = self.scrollbar
      && bar.contains(x, y)
    {
      self.close_lists();
      let height = self.view_height as usize;
      let max_top = self.drawn_rows.saturating_sub(height);
      self.top = if height <= 1 {
        0
      } else {
        ((y - bar.y) as usize * max_top) / (height - 1)
      };
      self.follow = false;
      return;
    }
    let Some(&(area, spot)) =
      self.hits.iter().rev().find(|(area, _)| area.contains(x, y))
    else {
      return;
    };
    self.popup = None;
    let index = match spot {
      Spot::Row(index)
      | Spot::Text(index)
      | Spot::Option(index, _)
      | Spot::Dropdown(index) => index,
    };
    self.focus = index;
    self.follow = true;
    let field = &mut self.fields[index];
    if field.mask().is_some() && matches!(spot, Spot::Text(_)) {
      field.masked = false;
      return;
    }
    match (&mut field.kind, spot) {
      (FieldKind::Toggle(on), _) => {
        *on = !*on;
        field.touch();
      }
      (FieldKind::Choice { selected, .. }, Spot::Option(_, option)) => {
        *selected = option;
        field.touch();
      }
      (
        FieldKind::Choice {
          options, selected, ..
        },
        Spot::Dropdown(_),
      ) => {
        if list.is_none() {
          self.list = Some((index, open_list(options.len(), *selected)));
        }
      }
      (FieldKind::Text { input, scroll, .. }, Spot::Text(_)) => {
        let column = *scroll + x.saturating_sub(area.x) as usize;
        let cursor = cursor_at_column(input.value(), column);
        input.handle(InputRequest::SetCursor(cursor));
      }
      _ => (),
    }
  }

  /// Draws the visible fields inside `area`, scrolling when they overflow;
  /// returns where the cursor goes, if a visible text field has the focus.
  pub fn render(
    &mut self,
    grid: &mut Grid,
    area: Rect,
    style: &BlockStyle,
    theme: &Theme,
  ) -> Option<Pos> {
    self.settle_focus();
    self.hits.clear();
    self.view_area = area;
    self.view_height = area.height;
    let visual_rows = self.visible_rows();
    let total = visual_rows.len();
    self.drawn_rows = total;
    let height = area.height as usize;
    if self.follow
      && height > 0
      && let Some(focus_row) = visual_rows
        .iter()
        .position(|row| (row.lead..row.end).contains(&self.focus))
    {
      self.top = self.top.min(focus_row);
      self.top = self.top.max((focus_row + 1).saturating_sub(height));
    }
    self.top = self.top.min(total.saturating_sub(height));

    let mut fields_area = area;
    if total > height && height > 0 && fields_area.width > 4 {
      let bar = fields_area.take_right(1);
      fields_area.take_right(1);
      draw_scrollbar(grid, bar, self.top, height, total, style, theme);
      self.scrollbar = Some(bar);
    } else {
      self.scrollbar = None;
    }

    let mut cursor = None;
    let error_style = style.error;
    let mut popup_at = None;
    let mut list_at = None;
    let end = (self.top + height).min(total);
    for (vrow, row) in visual_rows[self.top..end].iter().zip(fields_area.rows())
    {
      let lead = &self.fields[vrow.lead];
      if matches!(lead.kind, FieldKind::Divider) {
        let rule = Style {
          fg: theme.block.field_line.into(),
          ..style.text
        };
        let line_area = row.inner((0, 0, 0, 1));
        grid.draw_text(
          line_area,
          &"\u{2500}".repeat(line_area.width as usize),
          rule,
        );
        continue;
      }
      let mut rest = row;
      for index in vrow.lead..vrow.end {
        if index > vrow.lead && !self.shown(index) {
          continue;
        }
        let field = &mut self.fields[index];
        let focused = index == self.focus;
        if index == vrow.lead {
          self.hits.push((row, Spot::Row(index)));
          let marker = rest.take_left(1);
          if focused {
            grid.draw_text(marker, "\u{258e}", style.key);
          }
          let label = rest.take_left(self.label_width);
          let label_style = if field.error.is_some() {
            error_style
          } else if focused {
            style.key
          } else {
            style.dim
          };
          let pad = self.label_width as usize - field.label.width();
          grid.draw_text(
            label,
            &format!("{}{}", " ".repeat(pad), field.label),
            label_style,
          );
          rest.take_left(2);
        } else {
          rest.take_left(2);
        }
        let line = if field.error.is_some() {
          theme.block.error
        } else if focused {
          theme.block.border_focused
        } else {
          theme.block.field_line
        };
        let value_style = match field.inherited {
          true => style.dim,
          false => style.text,
        };
        let hint_w = field
          .error
          .as_ref()
          .or(field.hint.as_ref())
          .map_or(0, |hint| hint.width() as u16 + 2)
          .min(rest.width / 2);
        let mask = field.mask().map(Input::new);
        match &mut field.kind {
          FieldKind::Text {
            input,
            scroll,
            placeholder,
            suggestion,
            ..
          } => {
            let value_area = rest.take_left(rest.width.saturating_sub(hint_w));
            let mut mask_scroll = 0;
            let (shown_input, shown_scroll) = match &mask {
              Some(masked) => (masked, &mut mask_scroll),
              None => (&*input, scroll),
            };
            let pos = render_text_field(
              shown_input,
              shown_scroll,
              value_area,
              grid,
              placeholder,
              suggestion.as_deref(),
              &BlockStyle {
                text: value_style,
                ..*style
              },
              line,
            );
            self.hits.push((value_area, Spot::Text(index)));
            if focused && mask.is_none() {
              cursor = Some(pos);
            }
            if self.popup.as_ref().is_some_and(|p| p.field == index) {
              popup_at = Some(value_area);
            }
          }
          FieldKind::Toggle(on) => {
            let text = if *on { "[x]" } else { "[ ]" };
            let at = grid.draw_text(rest, text, value_style.set_bold(focused));
            rest.take_left(at.width + 2);
          }
          FieldKind::Choice {
            options,
            selected,
            dropdown: false,
          } => {
            for (i, option) in options.iter().enumerate() {
              let chosen = i == *selected;
              let (mark, attrs) = if chosen {
                ("(\u{2022}) ", value_style)
              } else {
                ("( ) ", style.dim)
              };
              let mark_attrs =
                if chosen && focused { style.key } else { attrs };
              let at = rest.take_left((mark.width() + option.width()) as u16);
              grid.draw_text(at, mark, mark_attrs);
              grid.draw_text(at.inner((0, 0, 0, 4)), option, attrs);
              self.hits.push((at, Spot::Option(index, i)));
              rest.take_left(3);
            }
          }
          FieldKind::Choice {
            options,
            selected,
            dropdown: true,
          } => {
            let width = options.iter().map(|o| o.width()).max().unwrap_or(0);
            let at = rest.take_left(width as u16 + 2);
            let under =
              |attrs: Style| attrs.set_underlined(true).ul_color(line.into());
            grid.fill_area(at, ' ', under(value_style));
            grid.draw_text(at, &options[*selected], under(value_style));
            let arrow = Rect {
              x: at.right() - 1,
              width: 1,
              ..at
            };
            let arrow_attrs = if focused { style.key } else { style.dim };
            grid.draw_text(arrow, "\u{25bc}", under(arrow_attrs));
            self.hits.push((at, Spot::Dropdown(index)));
            if self.list.as_ref().is_some_and(|(field, _)| *field == index) {
              list_at = Some(at);
            }
          }
          FieldKind::Divider => (),
        }
        if let Some(error) = &field.error {
          let mut at = rest;
          at.take_left(1);
          grid.draw_text(at, error, error_style);
        } else if let Some(hint) = &field.hint {
          let mut at = rest;
          at.take_left(1);
          grid.draw_text(at, hint, style.dim);
        }
      }
    }
    if let (Some(popup), Some(at)) = (&self.popup, popup_at) {
      self.render_popup(grid, popup, at, fields_area, style, theme);
    }
    if let Some(at) = list_at {
      self.render_list(grid, at, fields_area, style, theme);
    }
    cursor
  }

  /// Draws a dropdown's open list under `at`, or over it when `bounds`
  /// has more room there.
  fn render_list(
    &mut self,
    grid: &mut Grid,
    at: Rect,
    bounds: Rect,
    style: &BlockStyle,
    theme: &Theme,
  ) {
    let Some((field, list)) = &mut self.list else {
      return;
    };
    let FieldKind::Choice { options, .. } = &self.fields[*field].kind else {
      return;
    };
    let area = popover_area(at, bounds, at.width, options.len() as u16);
    for row in list.rows(area) {
      let option = &options[row.index];
      option_row(grid, row.area, option, row.selected, style, theme);
    }
  }

  fn render_popup(
    &self,
    grid: &mut Grid,
    popup: &Popup,
    at: Rect,
    bounds: Rect,
    style: &BlockStyle,
    theme: &Theme,
  ) {
    const SHOWN: usize = 6;
    let total = popup.candidates.len().saturating_sub(1).min(SHOWN);
    let box_area = popover_area(at, bounds, at.width, total as u16);
    let shown_max = box_area.height as usize;
    if shown_max == 0 {
      return;
    }
    // The typed word is candidate 0 and not listed; the window follows
    // the one put in.
    let start = popup.index.saturating_sub(1).saturating_sub(shown_max - 1);
    let shown: Vec<(usize, &String)> = popup
      .candidates
      .iter()
      .enumerate()
      .skip(1 + start)
      .take(shown_max)
      .collect();
    let width = shown
      .iter()
      .map(|(_, c)| c.width() as u16 + 2)
      .max()
      .unwrap_or(0)
      .min(box_area.width);
    for (row, (i, candidate)) in box_area.rows().zip(shown) {
      let area = Rect { width, ..row };
      option_row(grid, area, candidate, i == popup.index, style, theme);
    }
  }
}

/// A pop-over of up to `want` rows under `at`, or over it when `bounds`
/// has more room there.
fn popover_area(at: Rect, bounds: Rect, width: u16, want: u16) -> Rect {
  let below = bounds.bottom().saturating_sub(at.y + 1);
  let above = at.y.saturating_sub(bounds.y);
  if below >= want || below >= above {
    Rect::new(at.x, at.y + 1, width, below.min(want))
  } else {
    let rows = above.min(want);
    Rect::new(at.x, at.y - rows, width, rows)
  }
}

/// A scrollbar in a 1-column track for `height` visible rows of `total`.
fn draw_scrollbar(
  grid: &mut Grid,
  bar: Rect,
  top: usize,
  height: usize,
  total: usize,
  style: &BlockStyle,
  theme: &Theme,
) {
  let thumb_len = ((height * height) / total)
    .max(1)
    .min(height.saturating_sub(1).max(1));
  let max_top = total.saturating_sub(height);
  let max_pos = height.saturating_sub(thumb_len);
  let thumb_start = if max_top == 0 || max_pos == 0 {
    0
  } else {
    (top * max_pos + max_top / 2) / max_top
  };
  let track = Style {
    fg: theme.block.field_line.into(),
    ..style.text
  };
  let thumb = style.dim;
  for (i, cell) in bar.rows().enumerate() {
    let in_thumb = (thumb_start..thumb_start + thumb_len).contains(&i);
    let (glyph, attrs) = if in_thumb {
      ("\u{2503}", thumb)
    } else {
      ("\u{2502}", track)
    };
    grid.draw_text(cell, glyph, attrs);
  }
}

/// A list over the fields, its cursor on `selected` of `len` options.
fn open_list(len: usize, selected: usize) -> ListState {
  let mut list = ListState::new(0);
  list.reset(len);
  list.select(selected);
  list
}

/// An option of a list over the fields, lit under the cursor.
fn option_row(
  grid: &mut Grid,
  area: Rect,
  text: &str,
  lit: bool,
  style: &BlockStyle,
  theme: &Theme,
) {
  let attrs = match lit {
    true => Style {
      bg: theme.block.border_focused.into(),
      fg: theme.block.bg.into(),
      ..style.text
    },
    false => theme.block.modal_row(*style, true).text,
  };
  grid.fill_area(area, ' ', attrs);
  grid.draw_text(area.inner((0, 1)), text, attrs);
}

/// Directories that complete what is typed: `src/c` gives `src/console/`.
fn dir_candidates(base: &Path, typed: &str) -> Vec<String> {
  let (dir, prefix) = split_path(typed);
  let expanded = match dir.strip_prefix("~/") {
    Some(rest) => crate::runner::home_dir().unwrap_or_default().join(rest),
    None if dir.starts_with('/') => PathBuf::from(dir),
    None => base.join(dir),
  };
  let Ok(entries) = std::fs::read_dir(&expanded) else {
    return Vec::new();
  };
  // Names first: a directory such as node_modules has many entries, and
  // only the ones that match are looked at.
  let mut found: Vec<String> = entries
    .filter_map(Result::ok)
    .filter_map(|entry| Some((entry.file_name().into_string().ok()?, entry)))
    .filter(|(name, _)| name.starts_with(prefix))
    .filter(|(name, _)| !name.starts_with('.') || prefix.starts_with('.'))
    .filter(|(_, entry)| is_dir(entry))
    .map(|(name, _)| format!("{dir}{name}/"))
    .collect();
  found.sort();
  found
}

/// Joins each line that ends in `\` with the next. The next one's
/// indentation, there only for the eye, is one space.
fn join_continued_lines(text: &str) -> String {
  let text = text.replace("\r\n", "\n");
  let mut joined = String::with_capacity(text.len());
  let mut rest = text.as_str();
  while let Some(at) = rest.find("\\\n") {
    let (line, next) = (&rest[..at], &rest[at + 2..]);
    joined.push_str(line);
    let unindented = next.trim_start_matches([' ', '\t']);
    if unindented.len() < next.len() && !line.ends_with([' ', '\t']) {
      joined.push(' ');
    }
    rest = unindented;
  }
  joined.push_str(rest);
  joined
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::term::Size;

  fn key(code: KeyCode) -> Key {
    Key::new(code, KeyMods::NONE)
  }

  fn ctrl(c: char) -> Key {
    Key::new(KeyCode::Char(c), KeyMods::CONTROL)
  }

  fn typed(form: &mut Form, text: &str) {
    for c in text.chars() {
      form.handle_key(&key(KeyCode::Char(c)));
    }
  }

  #[test]
  fn continued_lines_join_as_the_shell_joins_them() {
    let join = join_continued_lines;
    assert_eq!(join("a \\\n  b \\\r\n\tc\n"), "a b c\n");
    assert_eq!(join("a\\\n  b"), "a b");
    assert_eq!(join("a\\\nb"), "ab");
    assert_eq!(join("a\nb \\"), "a\nb \\");
  }

  /// `C-x C-e` or `M-e` puts a text field out to the editor; what comes
  /// back is one line, and the same text leaves the field untouched.
  #[test]
  fn a_text_field_goes_to_the_editor_and_back() {
    let mut masked = Field::text("env", "Env", "KEY=secret");
    masked.masked = true;
    let mut form = Form::new(vec![
      Field::text("cmd", "Command", "npm run dev"),
      Field::toggle("auto", "Auto", false),
      masked,
    ]);
    assert_eq!(form.handle_key(&ctrl('x')), FormEvent::Keep);
    assert_eq!(form.handle_key(&ctrl('e')), FormEvent::Edit);
    assert_eq!(form.focused_label(), "Command");
    form.edited("npm run dev\n");
    assert!(!form.field("cmd").unwrap().touched);

    let alt_e = Key::new(KeyCode::Char('e'), KeyMods::ALT);
    assert_eq!(form.handle_key(&alt_e), FormEvent::Edit);
    form.edited("npm run dev \\\n  --port 3000\n\n");
    let cmd = form.field("cmd").unwrap();
    assert_eq!(cmd.value(), "npm run dev --port 3000");
    assert!(cmd.touched);

    // `C-e` alone goes to the end of the line.
    assert_eq!(form.handle_key(&ctrl('e')), FormEvent::Keep);
    // Not a toggle, nor a value that is hidden.
    form.handle_key(&key(KeyCode::Tab));
    assert_eq!(form.handle_key(&alt_e), FormEvent::Keep);
    form.handle_key(&key(KeyCode::Tab));
    assert_eq!(form.handle_key(&alt_e), FormEvent::Keep);
  }

  #[test]
  fn tabs_skip_hidden_fields_and_dividers() {
    let mut hidden = Field::text("skip", "Skip", "");
    hidden.hidden = true;
    let mut form = Form::new(vec![
      Field::text("name", "Name", ""),
      Field::divider(),
      hidden,
      Field::text("tags", "Tags", ""),
      Field::toggle("auto", "Auto", false),
    ]);
    assert_eq!(form.focused().unwrap().id, "name");
    form.handle_key(&key(KeyCode::Tab));
    assert_eq!(form.focused().unwrap().id, "tags");
    typed(&mut form, "a b");
    form.handle_key(&key(KeyCode::Down));
    assert_eq!(form.focused().unwrap().id, "auto");
    form.handle_key(&key(KeyCode::Char(' ')));
    assert!(form.field("auto").unwrap().on());
    assert_eq!(form.field("tags").unwrap().value(), "a b");
    form.handle_key(&key(KeyCode::Tab));
    assert_eq!(form.focused().unwrap().id, "name", "wraps around");
    form.handle_key(&Key::new(KeyCode::Tab, KeyMods::SHIFT));
    assert_eq!(form.focused().unwrap().id, "auto");
    assert_eq!(form.handle_key(&key(KeyCode::Enter)), FormEvent::Submit);
    assert_eq!(form.handle_key(&key(KeyCode::Esc)), FormEvent::Cancel);
  }

  #[test]
  fn completes_words_one_at_a_time_as_vim_does() {
    let words = vec!["db".to_string(), "dev".to_string(), "api".to_string()];
    let mut form = Form::new(vec![
      Field::text("deps", "Deps", "").complete(Completion::Words(words)),
    ]);
    typed(&mut form, "api d");
    form.handle_key(&ctrl('n'));
    assert_eq!(form.field("deps").unwrap().value(), "api db");
    form.handle_key(&ctrl('n'));
    assert_eq!(form.field("deps").unwrap().value(), "api dev");
    form.handle_key(&ctrl('n'));
    assert_eq!(form.field("deps").unwrap().value(), "api d", "typed again");
    form.handle_key(&ctrl('p'));
    form.handle_key(&ctrl('y'));
    assert_eq!(form.field("deps").unwrap().value(), "api dev");
    typed(&mut form, " ");
    form.handle_key(&ctrl('n'));
    assert_eq!(
      form.field("deps").unwrap().value(),
      "api dev db",
      "what is there already is not offered"
    );
    form.handle_key(&key(KeyCode::Esc));
    assert_eq!(form.field("deps").unwrap().value(), "api dev ");

    // Inside a word, what follows the cursor stays.
    typed(&mut form, "dx");
    form.handle_key(&key(KeyCode::Left));
    form.handle_key(&ctrl('n'));
    assert_eq!(form.field("deps").unwrap().value(), "api dev dbx");
    form.handle_key(&key(KeyCode::Esc));
    assert_eq!(form.field("deps").unwrap().value(), "api dev dx");
  }

  #[test]
  fn completion_keeps_the_suffix_when_it_joins_the_candidate() {
    let words = vec!["a🇺".to_string()];
    let mut form = Form::new(vec![
      Field::text("value", "Value", "a🇸").complete(Completion::Words(words)),
    ]);
    form.handle_key(&key(KeyCode::Left));
    form.handle_key(&ctrl('n'));
    let field = form.field("value").unwrap();
    assert_eq!(field.value(), "a🇺🇸");
    let FieldKind::Text { input, .. } = &field.kind else {
      unreachable!();
    };
    assert_eq!(input.cursor(), 3);

    form.handle_key(&key(KeyCode::Esc));
    assert_eq!(form.field("value").unwrap().value(), "a🇸");
  }

  #[test]
  fn clicks_focus_toggle_and_choose() {
    let mut form = Form::new(vec![
      Field::text("name", "Name", "x"),
      Field::choice("type", "Type", &["service", "job"], 0),
      Field::toggle("start", "Start", true),
    ]);
    let mut grid = Grid::new(
      Size {
        width: 40,
        height: 5,
      },
      0,
    );
    let theme = Theme::dark();
    let style = theme.block.modal();
    form.render(&mut grid, Rect::new(0, 0, 40, 3), &style, &theme);
    let click = |x: u16, y: u16| MouseEvent {
      kind: MouseEventKind::Down(MouseButton::Left),
      x: x as i32,
      y: y as i32,
      mods: KeyMods::NONE,
    };
    // Marker, label (5), two blanks: values start at 8; "(•) service",
    // then three blanks.
    form.handle_mouse(&click(8 + 14 + 1, 1));
    assert_eq!(form.field("type").unwrap().value(), "job");
    form.handle_mouse(&click(9, 2));
    assert!(!form.field("start").unwrap().on());
    assert_eq!(form.focused().unwrap().id, "start");
  }

  fn select_form() -> Form {
    Form::new(vec![
      Field::select(
        "stop",
        "Stop",
        vec!["SIGTERM".into(), "keys".into(), "command".into()],
        0,
      ),
      Field::text("stop.value", "", "").inline(),
      Field::text("timeout", "Timeout", ""),
    ])
  }

  #[test]
  fn a_select_steps_and_chooses_from_its_list() {
    let mut form = select_form();
    form.handle_key(&key(KeyCode::Right));
    assert_eq!(form.field("stop").unwrap().value(), "keys");
    form.handle_key(&key(KeyCode::Left));
    form.handle_key(&key(KeyCode::Char(' ')));
    form.handle_key(&key(KeyCode::Char('j')));
    form.handle_key(&key(KeyCode::Char('j')));
    assert_eq!(form.field("stop").unwrap().value(), "SIGTERM", "not yet");
    assert_eq!(form.handle_key(&key(KeyCode::Enter)), FormEvent::Keep);
    assert_eq!(form.field("stop").unwrap().value(), "command");
    // Esc closes the list and keeps what was chosen.
    form.handle_key(&key(KeyCode::Char(' ')));
    form.handle_key(&key(KeyCode::Char('k')));
    assert_eq!(form.handle_key(&key(KeyCode::Esc)), FormEvent::Keep);
    assert_eq!(form.field("stop").unwrap().value(), "command");
    assert_eq!(form.handle_key(&key(KeyCode::Enter)), FormEvent::Submit);
  }

  #[test]
  fn an_inline_field_shares_a_row_and_hides_with_it() {
    let mut form = select_form();
    assert_eq!(form.height(), 2);
    form.handle_key(&key(KeyCode::Tab));
    assert_eq!(form.focused().unwrap().id, "stop.value");
    form.field_mut("stop.value").unwrap().hidden = true;
    form.handle_key(&key(KeyCode::Tab));
    assert_eq!(form.focused().unwrap().id, "timeout", "off a hidden field");
    form.handle_key(&key(KeyCode::Tab));
    form.handle_key(&key(KeyCode::Tab));
    assert_eq!(form.focused().unwrap().id, "timeout", "skips the hidden");
    form.field_mut("stop.value").unwrap().hidden = false;
    form.field_mut("stop").unwrap().hidden = true;
    assert!(!form.shown(1), "an inline field goes with its row");
    assert_eq!(form.height(), 1);
  }

  #[test]
  fn divider_draws_a_rule_and_is_not_focusable() {
    let mut form = Form::new(vec![
      Field::text("name", "Name", ""),
      Field::divider(),
      Field::text("env", "Env", "A=1"),
    ]);
    let mut grid = Grid::new(
      Size {
        width: 20,
        height: 3,
      },
      0,
    );
    let theme = Theme::dark();
    form.render(
      &mut grid,
      Rect::new(0, 0, 20, 3),
      &theme.block.modal(),
      &theme,
    );
    assert_eq!(grid.row_text(1), format!(" {}", "\u{2500}".repeat(19)));
    assert_eq!(form.height(), 3);
  }

  #[test]
  fn scrolls_to_follow_focus_and_supports_wheel_and_paging() {
    let mut form = Form::new(vec![
      Field::text("f0", "F0", "v0"),
      Field::text("f1", "F1", "v1"),
      Field::divider(),
      Field::text("f2", "F2", "v2"),
      Field::text("f3", "F3", "v3"),
      Field::text("f4", "F4", "v4"),
    ]);
    let theme = Theme::dark();
    let style = theme.block.modal();
    let draw = |form: &mut Form| {
      let mut grid = Grid::new(
        Size {
          width: 30,
          height: 3,
        },
        0,
      );
      let cursor =
        form.render(&mut grid, Rect::new(0, 0, 30, 3), &style, &theme);
      let rows: Vec<String> = (0..3).map(|r| grid.row_text(r)).collect();
      (cursor, rows)
    };

    let (cursor, rows) = draw(&mut form);
    assert!(cursor.is_some());
    assert_eq!(form.scroll_top(), 0);
    assert!(rows[0].contains("F0") && rows[0].ends_with('\u{2503}'));
    assert!(rows[2].contains('\u{2500}') && rows[2].ends_with('\u{2502}'));

    // PageDown moves past the divider to the lower fields and scrolls.
    form.handle_key(&key(KeyCode::PageDown));
    assert_eq!(form.focused().unwrap().id, "f2");
    let (cursor, rows) = draw(&mut form);
    assert!(cursor.is_some());
    assert_eq!(form.scroll_top(), 1);
    assert!(rows[2].contains("F2"));

    // Wheel scrolls away without moving focus; off-screen cursor is hidden.
    form.handle_mouse(&MouseEvent {
      kind: MouseEventKind::ScrollDown,
      x: 5,
      y: 1,
      mods: KeyMods::NONE,
    });
    let (cursor, rows) = draw(&mut form);
    assert_eq!(form.focused().unwrap().id, "f2");
    assert_eq!(form.scroll_top(), 3);
    assert!(cursor.is_none() || rows[0].contains("F2"));
    assert!(rows[2].contains("F4"));

    // Scroll back to top so f2 (row 3) is off-screen.
    form.handle_mouse(&MouseEvent {
      kind: MouseEventKind::ScrollUp,
      x: 5,
      y: 1,
      mods: KeyMods::NONE,
    });
    let (cursor, _) = draw(&mut form);
    assert_eq!(form.scroll_top(), 0);
    assert_eq!(cursor, None, "off-screen focused text field hides cursor");

    // Typing snaps the scrolled-out focused field back into view.
    typed(&mut form, "x");
    let (cursor, rows) = draw(&mut form);
    assert!(cursor.is_some());
    assert_eq!(form.scroll_top(), 1);
    assert!(rows[2].contains("v2x"));

    // PageUp clamps at the first field without wrapping.
    form.handle_key(&key(KeyCode::PageUp));
    assert_eq!(form.focused().unwrap().id, "f0");
    form.handle_key(&key(KeyCode::PageUp));
    assert_eq!(form.focused().unwrap().id, "f0");
  }

  #[test]
  fn completion_popup_flips_above_near_bottom_of_viewport() {
    let words = vec!["db".to_string(), "dev".to_string()];
    let mut form = Form::new(vec![
      Field::text("f0", "F0", ""),
      Field::text("f1", "F1", ""),
      Field::text("f2", "F2", ""),
      Field::text("deps", "Deps", "d").complete(Completion::Words(words)),
    ]);
    form.focus("deps");
    form.handle_key(&ctrl('n'));
    let theme = Theme::dark();
    let style = theme.block.modal();
    let mut grid = Grid::new(
      Size {
        width: 30,
        height: 4,
      },
      0,
    );
    form.render(&mut grid, Rect::new(0, 0, 30, 4), &style, &theme);
    assert!(grid.row_text(3).contains("Deps"));
    assert!(grid.row_text(1).contains("db"));
    assert!(grid.row_text(2).contains("dev"));
  }

  /// Clicking in a horizontally scrolled text field places the cursor at
  /// the clicked column of the visible slice instead of jumping to the
  /// start of the value.
  #[test]
  fn click_in_scrolled_text_field_respects_horizontal_scroll() {
    let mut form =
      Form::new(vec![Field::text("cmd", "Cmd", "0123456789❤️cdefghi")]);
    let theme = Theme::dark();
    let style = theme.block.modal();
    // 1 (marker) + 3 (label) + 2 (gap) + 10 (value) = 16 columns.
    let area = Rect::new(0, 0, 16, 1);
    let draw = |form: &mut Form| {
      let mut grid = Grid::new(
        Size {
          width: area.width,
          height: area.height,
        },
        0,
      );
      let cursor = form.render(&mut grid, area, &style, &theme);
      (cursor, grid.row_text(0))
    };

    // The heart takes two columns at the start of the visible slice.
    let (cursor, row) = draw(&mut form);
    assert_eq!(cursor, Some(Pos { col: 15, row: 0 }));
    assert!(row.ends_with("❤️cdefghi"), "row={row:?}");

    // Clicking just after the heart keeps the scroll and moves the
    // cursor to the start of 'c'.
    form.handle_mouse(&MouseEvent {
      kind: MouseEventKind::Down(MouseButton::Left),
      x: 8,
      y: 0,
      mods: KeyMods::NONE,
    });
    let (cursor, row) = draw(&mut form);
    assert_eq!(cursor, Some(Pos { col: 8, row: 0 }));
    assert!(row.ends_with("❤️cdefghi"), "row={row:?}");
    typed(&mut form, "X");
    assert_eq!(form.field("cmd").unwrap().value(), "0123456789❤️Xcdefghi");
  }
}
