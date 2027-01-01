use crate::command::Command;
use crate::console::{action::Action, keymap::Keymap, theme::Theme};
use crate::term::{Grid, grid::Rect, key::Key, mouse::MouseEvent};

pub enum ModalResult {
  Keep,
  Close,
  /// Close the modal, then run the action.
  Run(Action),
  /// Keep the modal open, run the commands one after another, and tell
  /// it how that went (`Modal::issued`).
  Issue(Vec<Command>),
  /// Close the modal, saying this.
  CloseWith(String),
  /// Keep the modal open, carry a step of an update out, and tell it how
  /// that went (`Modal::update`).
  Update(super::update::UpdateStep),
  /// Close the modal and carry the reload out as chosen.
  ApplyReload(Box<crate::reload::Plan>),
  /// Close the modal and show what can be saved to dekit.yaml, of the
  /// runner the modal is for.
  ShowSave,
  /// Close the modal and save to dekit.yaml as chosen.
  Save(crate::tasks_save::SavePlan),
  /// Keep the modal open, and put the text on the clipboard.
  Copy {
    text: String,
    toast: &'static str,
  },
  /// Keep the modal open, and edit the text in the user's editor, in a
  /// file named to end in `suffix`, on a screen of `size`: the modal
  /// shows it (`Modal::editor`), then gets the text back
  /// (`Modal::edited`).
  Edit {
    text: String,
    suffix: &'static str,
    size: crate::term::Size,
  },
}

/// Commands a modal issued, one of which failed.
pub struct IssueError {
  /// How many went in before it.
  pub done: usize,
  pub message: String,
}

pub trait Modal: Send {
  fn handle_key(&mut self, key: &Key) -> ModalResult;

  /// Whether what it does is done to whatever has the focus by then, so
  /// it is of no use once that is another project or tab.
  fn acts_on_focus(&self) -> bool {
    false
  }

  /// Mouse input inside the modal while it is open. Ignored unless the
  /// modal says otherwise.
  fn handle_mouse(&mut self, _mouse: &MouseEvent) -> ModalResult {
    ModalResult::Keep
  }

  /// A press outside the modal: closes it unless it says otherwise.
  fn click_outside(&mut self) -> ModalResult {
    ModalResult::Close
  }

  /// Text pasted while the modal is open. Ignored unless the modal says
  /// otherwise.
  fn handle_paste(&mut self, _text: &str) -> ModalResult {
    ModalResult::Keep
  }

  /// Width and height, given the frame the modal is centered in.
  fn size(&self, frame: Rect) -> (u16, u16);

  /// What the shade under the modal leaves alone: the control it
  /// dropped down from, if any.
  fn unshaded(&self) -> Option<Rect> {
    None
  }

  fn render(&mut self, grid: &mut Grid, keymap: &Keymap, theme: &Theme);

  /// How the commands it issued went; closes it unless one failed.
  fn issued(&mut self, result: Result<(), IssueError>) -> ModalResult {
    match result {
      Ok(()) => ModalResult::Close,
      Err(_) => ModalResult::Keep,
    }
  }

  /// The editor it asked for, open until it exits or is dropped.
  fn editor(&mut self, _editor: crate::console::editor::Editor) {}

  /// The text it asked to edit, as the editor left it, or why not.
  fn edited(&mut self, _edited: Result<String, String>) {}

  /// How a step of the update it asked for went.
  fn update(&mut self, _event: super::update::UpdateEvent) -> ModalResult {
    ModalResult::Keep
  }

  /// What the runner gives a task added now where its entry says
  /// nothing.
  fn defaults(&mut self, _defaults: &crate::spec::TaskEntryYaml) {}

  fn area(&self, frame: Rect) -> Rect {
    let (w, h) = self.size(frame);
    frame.centered(w, h)
  }
}
