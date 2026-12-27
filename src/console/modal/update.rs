//! The update dialog: this console's dekit first, then a row per running
//! runner, each to switch or leave. It goes by steps the console carries
//! out for it: install a release if there is a later one, switch the
//! runners live, offer to restart those that refuse (or to stop those
//! whose folder is gone), and go on in the new dekit. What it runs is
//! behind once its file holds another dekit, so a build is an update as a
//! release is.

use std::path::PathBuf;

use crate::binary::Build;
use crate::console::{
  action::Action,
  keymap::Keymap,
  theme::Theme,
  ui_header::runner_name,
  widgets::{
    border::draw_hints,
    list::{CheckRow, ListState, draw_check_rows},
    wrap::wrap,
  },
};
use crate::dekit::update::{Found, FoundClient, Release};
use crate::runner::{
  RunnerSpec, home_dir, lockfile::now_secs, projects::tilde_with,
};
use crate::term::{
  Grid,
  grid::Rect,
  key::{Key, KeyCode, KeyMods},
  mouse::MouseEvent,
};

use super::{
  modal::{Modal, ModalResult},
  runner_select::age,
};

/// Rows of the pane under the list: where the selected one is, and what
/// there is to say.
const DETAIL: u16 = 4;

/// What the dialog has the console do next.
pub enum UpdateStep {
  Install { version: String },
  Switch(Vec<Switch>),
  Reopen { toast: String },
}

/// A runner to bring to `binary`.
pub struct Switch {
  pub runner: RunnerSpec,
  pub binary: PathBuf,
  pub how: How,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum How {
  /// With its tasks running.
  Live,
  Restart,
  /// It can't be started again: its folder is gone.
  Stop,
}

/// How a step went.
pub enum UpdateEvent {
  Found(Result<Found, String>),
  Installed(Result<Build, String>),
  Switched {
    runner: RunnerSpec,
    result: Result<(), Refusal>,
  },
  NotReopened(String),
}

impl UpdateEvent {
  /// What the user is to know of it, the dialog open or not.
  pub fn error(&self) -> Option<String> {
    match self {
      UpdateEvent::Installed(Err(why)) => Some(why.clone()),
      UpdateEvent::Switched {
        runner,
        result: Err(refusal),
      } => Some(format!("{}: {}", runner_name(runner), refusal.why)),
      _ => None,
    }
  }
}

pub struct Refusal {
  pub why: String,
  /// What can be done instead.
  pub offer: Option<How>,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
  /// What there is to update is being found.
  Looking,
  /// The user picks.
  Ready,
  /// A step is carried out.
  Working,
  /// Some runners refused, and the user picks which to restart or stop.
  Offering,
}

struct Row {
  runner: RunnerSpec,
  binary: PathBuf,
  was: String,
  /// What it switches to, as the row says it.
  to: Option<String>,
  taken: bool,
  state: RowState,
}

enum RowState {
  Current,
  /// What its file holds can't be told.
  Unknown(String),
  Behind,
  Busy(How),
  Done(How),
  Refused(Refusal),
  /// Refused, and left as it was.
  Left(String),
}

pub struct UpdateModal {
  phase: Phase,
  client: Option<FoundClient>,
  rows: Vec<Row>,
  /// Why the last step on this dekit itself, or the search, failed.
  error: Option<String>,
  /// The client, then the runners.
  list: ListState,
}

impl UpdateModal {
  pub fn new() -> Self {
    UpdateModal {
      phase: Phase::Looking,
      client: None,
      rows: Vec::new(),
      error: None,
      list: ListState::new(1),
    }
  }

  fn found(&mut self, found: Found) {
    let Found { client, runners } = found;
    let installs = match &client.release {
      Release::Install(version) => Some(version),
      _ => None,
    };
    let rows = runners.into_iter().map(|runner| {
      let (to, state) = match (runner.next, installs) {
        (_, Some(version)) if runner.binary == client.binary => {
          (Some(version.clone()), RowState::Behind)
        }
        (Ok(Some(held)), _) => {
          (Some(named(&held, &runner.version)), RowState::Behind)
        }
        (Ok(None), _) => (None, RowState::Current),
        (Err(why), _) => (None, RowState::Unknown(why)),
      };
      Row {
        runner: runner.runner,
        binary: runner.binary,
        was: runner.version,
        to,
        taken: true,
        state,
      }
    });
    self.rows = rows.collect();
    self.client = Some(client);
    self.list.set(self.rows.len() + 1, 0);
    self.phase = Phase::Ready;
  }

  /// Whether the row is to pick now.
  fn picks(&self, row: &Row) -> bool {
    row.to_do(self.phase).is_some()
  }

  fn picked(&self) -> usize {
    let picked = |row: &&Row| row.taken && self.picks(row);
    self.rows.iter().filter(picked).count()
  }

  fn toggle(&mut self, index: usize) {
    let row = index.checked_sub(1);
    if let Some(row) = row.filter(|row| self.picks(&self.rows[*row])) {
      self.rows[row].taken = !self.rows[row].taken;
    }
  }

  fn toggle_all(&mut self) {
    let picks: Vec<bool> = self.rows.iter().map(|r| self.picks(r)).collect();
    let rows = || picks.iter().enumerate().filter(|(_, picks)| **picks);
    let all = rows().all(|(row, _)| self.rows[row].taken);
    for (row, _) in rows() {
      self.rows[row].taken = !all;
    }
  }

  /// Whether the client itself has something to go to.
  fn client_behind(&self) -> bool {
    self.client.as_ref().is_some_and(|client| {
      matches!(client.release, Release::Install(_))
        || matches!(client.next, Ok(Some(_)))
    })
  }

  /// Whether there is something to update, as picked.
  fn updates(&self) -> bool {
    self.client_behind() || self.picked() > 0
  }

  /// Whether something could not be told, as in the middle of a build:
  /// looking again may tell.
  fn unsure(&self) -> bool {
    let row = |row: &Row| matches!(row.state, RowState::Unknown(_));
    self.rows.iter().any(row)
      || self.client.as_ref().is_none_or(|client| {
        client.next.is_err() || matches!(client.release, Release::Unknown(_))
      })
  }

  fn restarting(&self) -> bool {
    let rows = &mut self.rows.iter();
    rows.any(|row| matches!(row.state, RowState::Busy(How::Restart)))
  }

  /// Gives the console the next step there is, or ends the update.
  fn advance(&mut self) -> ModalResult {
    let Some(client) = &self.client else {
      return ModalResult::Close;
    };
    self.error = None;
    self.phase = Phase::Working;
    if let Release::Install(version) = &client.release {
      return ModalResult::Update(UpdateStep::Install {
        version: version.clone(),
      });
    }
    let switches = self.take(Phase::Ready);
    if !switches.is_empty() {
      return ModalResult::Update(UpdateStep::Switch(switches));
    }
    self.phase = Phase::Offering;
    if let Some(row) = self.rows.iter().position(|row| self.picks(row)) {
      self.list.select(row + 1);
      return ModalResult::Keep;
    }
    self.finish()
  }

  /// The picked rows there is something to do with in `phase`, on their
  /// way.
  fn take(&mut self, phase: Phase) -> Vec<Switch> {
    let rows = self.rows.iter_mut().filter(|row| row.taken);
    rows
      .filter_map(|row| {
        let how = row.to_do(phase)?;
        row.state = RowState::Busy(how);
        Some(Switch {
          runner: row.runner.clone(),
          binary: row.binary.clone(),
          how,
        })
      })
      .collect()
  }

  /// The runners that refused get what was offered if picked, else are
  /// left.
  fn take_offers(&mut self) -> ModalResult {
    self.phase = Phase::Working;
    let switches = self.take(Phase::Offering);
    self.leave_refused();
    if switches.is_empty() {
      return self.finish();
    }
    ModalResult::Update(UpdateStep::Switch(switches))
  }

  fn leave_refused(&mut self) {
    for row in &mut self.rows {
      if let RowState::Refused(refusal) = &mut row.state {
        row.state = RowState::Left(std::mem::take(&mut refusal.why));
      }
    }
  }

  /// The runners are done: goes on in the new dekit, or closes unless a
  /// row says why its runner could not be switched.
  fn finish(&mut self) -> ModalResult {
    let Some(client) = &self.client else {
      return ModalResult::Close;
    };
    if let Ok(Some(held)) = &client.next {
      let what = match held.version == client.version {
        true => "a new build of dekit",
        false => "dekit",
      };
      self.phase = Phase::Working;
      return ModalResult::Update(UpdateStep::Reopen {
        toast: format!("Updated to {what} {}.", held.version),
      });
    }
    let refused = |row: &Row| matches!(row.state, RowState::Refused(_));
    if self.rows.iter().any(refused) {
      self.phase = Phase::Ready;
      return ModalResult::Keep;
    }
    let done = self.rows.iter().filter_map(|row| match row.state {
      RowState::Done(how) => Some(how),
      _ => None,
    });
    let (stopped, switched): (Vec<How>, Vec<How>) =
      done.partition(|how| *how == How::Stop);
    ModalResult::CloseWith(match (switched.len(), stopped.len()) {
      (0, 0) => return ModalResult::Close,
      (n, 0) => format!("Updated {}.", runners(n)),
      (0, n) => format!("Stopped {}.", runners(n)),
      (n, m) => format!("Updated {}, stopped {m}.", runners(n)),
    })
  }

  fn client_row(&self, client: &FoundClient) -> CheckRow {
    let installs = matches!(client.release, Release::Install(_));
    let (to, does) = match (&client.release, &client.next) {
      (Release::Install(version), _) => {
        (Some(version.clone()), "installs, then opens here")
      }
      (_, Ok(Some(held))) => (Some(named(held, &client.version)), "opens here"),
      (_, Err(_)) | (Release::Unknown(_), _) => (None, ""),
      (Release::Manual { version, .. }, _) => {
        (Some(version.clone()), "to be installed first")
      }
      (Release::Current, _) => (None, "up to date"),
    };
    let unsure = does
      .is_empty()
      .then(|| "can't tell what is new".to_string());
    let switching = self.rows.iter().any(|row| row.is_busy());
    let working = self.phase == Phase::Working && self.client_behind();
    let (mark, does) = match working {
      true if installs => ("·", "installing…"),
      true if !switching => ("·", "opening it…"),
      _ => ("", does),
    };
    CheckRow {
      taken: None,
      mark: match self.error.is_some() || unsure.is_some() {
        true => "✕",
        false => mark,
      },
      path: "client".to_string(),
      what: what(&client.version, to.as_deref(), does),
      note: unsure,
    }
  }

  fn row(&self, row: &Row) -> CheckRow {
    let stops = match &row.state {
      RowState::Busy(how) | RowState::Done(how) => *how == How::Stop,
      _ => row.to_do(Phase::Offering) == Some(How::Stop),
    };
    let to = row.to.as_deref().filter(|_| !stops);
    let (mark, does, note) = match &row.state {
      RowState::Current => ("", "up to date", None),
      RowState::Unknown(_) => ("✕", "", Some("can't tell what is new")),
      RowState::Behind => ("", "", None),
      RowState::Busy(How::Live) => ("·", "switching…", None),
      RowState::Busy(How::Restart) => ("·", "restarting…", None),
      RowState::Busy(How::Stop) => ("·", "stopping…", None),
      RowState::Done(How::Stop) => ("✓", "stopped", None),
      RowState::Done(_) => ("✓", "", None),
      RowState::Refused(refusal) => match refusal.offer {
        Some(How::Stop) => {
          ("✕", "", Some("its folder is gone, so it can only stop"))
        }
        Some(_) => ("✕", "", Some("can't switch live")),
        None => ("✕", "", Some("being switched elsewhere")),
      },
      RowState::Left(_) => ("✕", "", Some("left as it was")),
    };
    CheckRow {
      taken: self.picks(row).then_some(row.taken),
      mark,
      path: runner_name(&row.runner),
      what: what(&row.was, to, does),
      note: note.map(str::to_string),
    }
  }

  /// Where the selected row is, and what there is to say of it, or else
  /// of the update.
  fn detail(&self) -> (String, String) {
    let Some(client) = &self.client else {
      let looking = "Looking for a new dekit…".to_string();
      return (String::new(), self.error.clone().unwrap_or(looking));
    };
    let selected = self.list.selected().and_then(|row| row.checked_sub(1));
    let row = selected.and_then(|row| self.rows.get(row));
    let place = row.map_or(&client.binary, |row| &row.runner.root);
    let place = tilde_with(place, home_dir().as_deref());
    let refused = row.and_then(|row| match &row.state {
      RowState::Unknown(why) | RowState::Left(why) => Some(why.clone()),
      RowState::Refused(refusal) => Some(refusal.why.clone()),
      _ => None,
    });
    let held = client.next.as_ref().err().cloned();
    let said = refused.or(self.error.clone()).or(held);
    let said = said.unwrap_or_else(|| match &client.release {
      Release::Manual {
        version,
        command,
        moves,
      } => {
        let then = match moves {
          true => {
            "start dekit again, then run `dekit runner upgrade` in each project"
          }
          false => "then open this again",
        };
        format!("dekit {version} is out. Run `{command}`, {then}.")
      }
      Release::Unknown(why) => format!("Can't look for a release: {why}"),
      _ if self.updates() => String::new(),
      _ if self.phase != Phase::Ready => String::new(),
      _ => "Nothing to update.".to_string(),
    });
    (place, said)
  }

  fn command(&self) -> Option<&'static str> {
    match self.client.as_ref()?.release {
      Release::Manual { command, .. } => Some(command),
      _ => None,
    }
  }
}

impl Row {
  fn is_busy(&self) -> bool {
    matches!(self.state, RowState::Busy(_))
  }

  /// What there is to do with it in `phase`, if the user agrees.
  fn to_do(&self, phase: Phase) -> Option<How> {
    match (&self.state, phase) {
      (RowState::Behind, Phase::Ready) => Some(How::Live),
      (RowState::Refused(refusal), Phase::Offering) => refusal.offer,
      _ => None,
    }
  }
}

/// What Enter does with the runners offered a restart or a stop.
fn offer(restarts: usize, stops: usize) -> String {
  match (restarts, stops) {
    (0, 0) => "go on".to_string(),
    (1, 0) => "restart 1 runner, stops its tasks".to_string(),
    (n, 0) => format!("restart {n} runners, stops their tasks"),
    (0, n) => format!("stop {}", runners(n)),
    (n, m) => format!("restart {}, stop {m}", runners(n)),
  }
}

fn runners(n: usize) -> String {
  match n {
    1 => "1 runner".to_string(),
    n => format!("{n} runners"),
  }
}

fn what(was: &str, to: Option<&str>, does: &str) -> String {
  let versions = match to {
    Some(to) => format!("{was} → {to}"),
    None => was.to_string(),
  };
  match does.is_empty() {
    true => versions,
    false => format!("{versions}  {does}"),
  }
}

/// A dekit to go to from version `was`: by its version, or as a build of
/// the same one, by its age.
fn named(held: &Build, was: &str) -> String {
  if held.version != was {
    return held.version.clone();
  }
  let age = age(now_secs(), held.stamp.modified_ms / 1000);
  format!("new build, {age}")
}

impl Modal for UpdateModal {
  fn handle_key(&mut self, key: &Key) -> ModalResult {
    match (key.code, key.mods) {
      (KeyCode::Esc, KeyMods::NONE) if self.phase == Phase::Offering => {
        self.leave_refused();
        return self.finish();
      }
      // The console must be there to start again what it stops.
      (KeyCode::Esc, KeyMods::NONE) if self.restarting() => (),
      (KeyCode::Esc, KeyMods::NONE) => return ModalResult::Close,
      (KeyCode::Enter, KeyMods::NONE) => match self.phase {
        Phase::Ready if self.updates() => {
          return self.advance();
        }
        Phase::Ready if self.unsure() => {
          return ModalResult::Run(Action::ShowUpdate);
        }
        Phase::Ready => return ModalResult::Close,
        Phase::Offering => return self.take_offers(),
        Phase::Looking | Phase::Working => (),
      },
      (KeyCode::Char('y'), KeyMods::NONE) => {
        if let Some(command) = self.command() {
          return ModalResult::Copy {
            text: command.to_string(),
            toast: "Copied the command.",
          };
        }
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

  /// A stray click does not end an update on its way.
  fn click_outside(&mut self) -> ModalResult {
    match self.phase {
      Phase::Looking | Phase::Ready => ModalResult::Close,
      Phase::Working | Phase::Offering => ModalResult::Keep,
    }
  }

  fn update(&mut self, event: UpdateEvent) -> ModalResult {
    match event {
      UpdateEvent::Found(Ok(found)) => self.found(found),
      UpdateEvent::Installed(Ok(held)) => {
        if let Some(client) = &mut self.client {
          client.release = Release::Current;
          client.next = Ok(Some(held));
        }
        return self.advance();
      }
      UpdateEvent::Found(Err(why))
      | UpdateEvent::Installed(Err(why))
      | UpdateEvent::NotReopened(why) => {
        self.error = Some(why);
        self.list.select(0);
        self.phase = Phase::Ready;
      }
      UpdateEvent::Switched { runner, result } => {
        let mut rows = self.rows.iter_mut();
        if let Some(row) = rows.find(|row| row.runner == runner)
          && let RowState::Busy(how) = row.state
        {
          row.state = match result {
            Ok(()) => RowState::Done(how),
            Err(refusal) => RowState::Refused(refusal),
          };
        }
        if !self.rows.iter().any(Row::is_busy) {
          return self.advance();
        }
      }
    }
    ModalResult::Keep
  }

  fn size(&self, frame: Rect) -> (u16, u16) {
    let rows = (self.rows.len() as u16 + 1).min(14);
    let height = 2 + rows + 1 + DETAIL;
    (84.min(frame.width), height.min(frame.height))
  }

  fn render(&mut self, grid: &mut Grid, _keymap: &Keymap, theme: &Theme) {
    let area = self.area(grid.area());
    let style = theme.block.modal();
    let mut block = style.draw(grid, area);
    block.title(" Update dekit ", style.title);
    let inner = block.inner().inner((0, 1));

    let mut detail = inner;
    let list_area = detail.take_top(inner.height.saturating_sub(DETAIL + 1));
    let client = self.client.iter().map(|client| self.client_row(client));
    let rows: Vec<CheckRow> = client
      .chain(self.rows.iter().map(|row| self.row(row)))
      .collect();
    draw_check_rows(
      grid,
      list_area,
      &mut self.list,
      &rows,
      style,
      &theme.block,
    );
    let sep = detail.take_top(1);
    grid.separator(area, sep.y, style.border);
    let (place, said) = self.detail();
    grid.draw_text(detail.take_top(1), &place, style.dim);
    for (row, line) in detail.rows().zip(wrap(&said, detail.width)) {
      grid.draw_text(row, &line, style.text);
    }

    let picks = self.rows.iter().filter(|row| self.picks(row)).count();
    let offered = |how: How| {
      let takes = |row: &&Row| row.taken && row.to_do(self.phase) == Some(how);
      self.rows.iter().filter(takes).count()
    };
    let offer = offer(offered(How::Restart), offered(How::Stop));
    let mut hints = Vec::new();
    if self.command().is_some() {
      hints.push(("y", "copy command"));
    }
    if picks > 0 {
      hints.extend([("<Space>", "toggle"), ("a", "all")]);
    }
    match self.phase {
      Phase::Ready if self.updates() => {
        hints.extend([("<CR>", "update"), ("<Esc>", "close")]);
      }
      Phase::Ready if self.unsure() => {
        hints.extend([("<CR>", "look again"), ("<Esc>", "close")]);
      }
      Phase::Looking | Phase::Ready => hints.push(("<Esc>", "close")),
      Phase::Working if self.restarting() => (),
      Phase::Working => hints.push(("<Esc>", "stop after this")),
      Phase::Offering => {
        hints.extend([("<CR>", offer.as_str()), ("<Esc>", "skip")]);
      }
    }
    draw_hints(grid, area, &hints, &style);
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::binary::FileStamp;
  use crate::dekit::update::FoundRunner;
  use crate::runner::RunnerKind;
  use crate::term::Size;

  fn held(version: &str) -> Build {
    let stamp = FileStamp {
      size: 1,
      modified_ms: 0,
    };
    Build {
      version: version.to_string(),
      stamp,
    }
  }

  fn client(next: Option<&str>, release: Release) -> FoundClient {
    FoundClient {
      binary: "/opt/dekit".into(),
      version: "0.12.1".to_string(),
      next: Ok(next.map(held)),
      release,
    }
  }

  fn spec(name: &str) -> RunnerSpec {
    RunnerSpec {
      kind: RunnerKind::Project,
      root: format!("/dev/{name}").into(),
    }
  }

  fn runner(name: &str, binary: &str, next: Option<&str>) -> FoundRunner {
    FoundRunner {
      runner: spec(name),
      version: "0.12.1".to_string(),
      binary: binary.into(),
      next: Ok(next.map(held)),
    }
  }

  fn open(client: FoundClient, runners: Vec<FoundRunner>) -> UpdateModal {
    let mut modal = UpdateModal::new();
    let found = Found { client, runners };
    let shown = modal.update(UpdateEvent::Found(Ok(found)));
    assert!(matches!(shown, ModalResult::Keep));
    modal
  }

  fn press(modal: &mut UpdateModal, key: &str) -> ModalResult {
    modal.handle_key(&Key::parse(&format!("<{key}>")).unwrap())
  }

  fn drawn(modal: &mut UpdateModal) -> String {
    let size = Size {
      width: 80,
      height: 20,
    };
    let mut grid = Grid::new(size, 0);
    modal.render(&mut grid, &Keymap::default(), &Theme::dark());
    (0..20).map(|row| grid.row_text(row) + "\n").collect()
  }

  /// The root of each, and the file it is to go to.
  fn roots(switches: &[Switch]) -> Vec<(&str, &str)> {
    let paths = switches.iter().map(|s| (&s.runner.root, &s.binary));
    paths
      .map(|(root, file)| (root.to_str().unwrap(), file.to_str().unwrap()))
      .collect()
  }

  fn switched(name: &str, result: Result<(), Refusal>) -> UpdateEvent {
    UpdateEvent::Switched {
      runner: spec(name),
      result,
    }
  }

  fn refusal(offer: How) -> Result<(), Refusal> {
    Err(Refusal {
      why: "the snapshot is too old".to_string(),
      offer: Some(offer),
    })
  }

  /// A release: installed first, then the runners switched, each to its
  /// own file, one that refuses restarted only once that is agreed to,
  /// and the console opened again last.
  #[test]
  fn a_release_is_installed_switched_to_and_opened() {
    let mut modal = open(
      client(None, Release::Install("0.13.0".to_string())),
      vec![
        runner("api", "/opt/dekit", None),
        runner("shop", "/pin/dekit", None),
        runner("web", "/opt/dekit", None),
      ],
    );
    let text = drawn(&mut modal);
    assert!(text.contains("client  0.12.1 → 0.13.0  installs"), "{text}");
    assert!(text.contains("[x]   api     0.12.1 → 0.13.0"), "{text}");
    assert!(text.contains("shop    0.12.1  up to date"), "{text}");

    let step = press(&mut modal, "Enter");
    let ModalResult::Update(UpdateStep::Install { version }) = step else {
      panic!("does not install");
    };
    assert_eq!(version, "0.13.0");
    assert!(drawn(&mut modal).contains("installing…"));
    let step = modal.update(UpdateEvent::Installed(Ok(held("0.13.0"))));
    let ModalResult::Update(UpdateStep::Switch(switches)) = step else {
      panic!("does not switch");
    };
    assert_eq!(
      roots(&switches),
      [("/dev/api", "/opt/dekit"), ("/dev/web", "/opt/dekit")]
    );
    assert!(matches!(
      modal.update(switched("api", Ok(()))),
      ModalResult::Keep
    ));
    assert!(matches!(
      modal.update(switched("web", refusal(How::Restart))),
      ModalResult::Keep
    ));
    let text = drawn(&mut modal);
    assert!(text.contains("✓ api"), "{text}");
    assert!(text.contains("[x] ✕ web"), "{text}");
    assert!(text.contains("the snapshot is too old"), "{text}");
    assert!(text.contains("restart 1 runner, stops its tasks"), "{text}");

    let step = press(&mut modal, "Enter");
    let ModalResult::Update(UpdateStep::Switch(restarts)) = step else {
      panic!("does not restart");
    };
    assert_eq!(roots(&restarts), [("/dev/web", "/opt/dekit")]);
    assert_eq!(restarts[0].how, How::Restart);
    // Left in the middle, the runner would stay stopped.
    assert!(matches!(press(&mut modal, "Esc"), ModalResult::Keep));
    assert!(!drawn(&mut modal).contains("<Esc>"));
    let step = modal.update(switched("web", Ok(())));
    let ModalResult::Update(UpdateStep::Reopen { toast }) = step else {
      panic!("does not open the new dekit");
    };
    assert_eq!(toast, "Updated to dekit 0.13.0.");
  }

  /// A build has the version it had: no install, and what is left out
  /// stays as it is.
  #[test]
  fn a_build_is_an_update_too() {
    let next = Some("0.12.1");
    let runners = || {
      vec![
        runner("api", "/opt/dekit", next),
        runner("web", "/opt/dekit", next),
      ]
    };
    let mut modal = open(client(next, Release::Current), runners());
    let text = drawn(&mut modal);
    assert!(text.contains("api     0.12.1 → new build, "), "{text}");
    press(&mut modal, "j");
    press(&mut modal, "Space");
    let step = press(&mut modal, "Enter");
    let ModalResult::Update(UpdateStep::Switch(switches)) = step else {
      panic!("does not switch");
    };
    assert_eq!(roots(&switches), [("/dev/web", "/opt/dekit")]);
    // Refused and skipped: the console still goes on in the new build.
    let refused = switched("web", refusal(How::Restart));
    assert!(matches!(modal.update(refused), ModalResult::Keep));
    let step = press(&mut modal, "Esc");
    let ModalResult::Update(UpdateStep::Reopen { toast }) = step else {
      panic!("does not open the new build");
    };
    assert_eq!(toast, "Updated to a new build of dekit 0.12.1.");

    // With every runner left out, the client goes alone.
    let mut modal = open(client(next, Release::Current), runners());
    press(&mut modal, "a");
    assert!(matches!(
      press(&mut modal, "Enter"),
      ModalResult::Update(UpdateStep::Reopen { .. })
    ));
    // It did not run: the update can be tried again.
    let failed = UpdateEvent::NotReopened("it does not run".to_string());
    modal.update(failed);
    assert!(drawn(&mut modal).contains("it does not run"));
    assert!(matches!(
      press(&mut modal, "Enter"),
      ModalResult::Update(UpdateStep::Reopen { .. })
    ));
  }

  /// A runner whose folder is gone can't be started again: it is offered
  /// a stop, and no other runner is stopped for good.
  #[test]
  fn a_runner_without_its_folder_is_stopped() {
    let next = Some("0.13.0");
    let mut modal = open(
      client(None, Release::Current),
      vec![
        runner("api", "/opt/dekit", next),
        runner("web", "/opt/dekit", next),
      ],
    );
    press(&mut modal, "Enter");
    modal.update(switched("api", refusal(How::Restart)));
    modal.update(switched("web", refusal(How::Stop)));
    let text = drawn(&mut modal);
    assert!(
      text.contains("web     0.12.1  (its folder is gone"),
      "{text}"
    );
    assert!(text.contains("restart 1 runner, stop 1"), "{text}");
    let step = press(&mut modal, "Enter");
    let ModalResult::Update(UpdateStep::Switch(switches)) = step else {
      panic!("does not go on");
    };
    let how: Vec<How> = switches.iter().map(|s| s.how).collect();
    assert_eq!(how, [How::Restart, How::Stop]);
    modal.update(switched("web", Ok(())));
    let text = drawn(&mut modal);
    assert!(text.contains("✓ web     0.12.1  stopped"), "{text}");
    let ModalResult::CloseWith(said) = modal.update(switched("api", Ok(())))
    else {
      panic!("does not close");
    };
    assert_eq!(said, "Updated 1 runner, stopped 1.");
  }

  /// A console that is not behind stays open, and says how it went.
  #[test]
  fn only_runners_behind_leave_the_console_as_it_is() {
    let mut modal = open(
      client(None, Release::Current),
      vec![runner("web", "/pin/dekit", Some("0.13.0"))],
    );
    let step = press(&mut modal, "Enter");
    assert!(matches!(step, ModalResult::Update(UpdateStep::Switch(_))));
    let done = switched("web", Ok(()));
    let ModalResult::CloseWith(said) = modal.update(done) else {
      panic!("does not close");
    };
    assert_eq!(said, "Updated 1 runner.");
  }

  #[test]
  fn says_when_there_is_nothing_to_do_here() {
    let runners = || vec![runner("web", "/opt/dekit", None)];
    let mut modal = open(client(None, Release::Current), runners());
    assert!(drawn(&mut modal).contains("Nothing to update."));
    assert!(matches!(press(&mut modal, "Enter"), ModalResult::Close));

    let release = Release::Manual {
      version: "0.13.0".to_string(),
      command: "npm install -g @dekit/cli@latest",
      moves: false,
    };
    let mut modal = open(client(None, release), runners());
    let text = drawn(&mut modal);
    assert!(text.contains("dekit 0.13.0 is out."), "{text}");
    assert!(
      text.contains("0.12.1 → 0.13.0  to be installed first"),
      "{text}"
    );
    let ModalResult::Copy { text, .. } = press(&mut modal, "y") else {
      panic!("does not copy");
    };
    assert_eq!(text, "npm install -g @dekit/cli@latest");

    // In the middle of a build, say.
    let mut client = client(None, Release::Current);
    client.next = Err("cannot read /opt/dekit".to_string());
    let mut modal = open(client, runners());
    let text = drawn(&mut modal);
    assert!(text.contains("cannot read /opt/dekit"), "{text}");
    assert!(text.contains("client  0.12.1  (can't tell"), "{text}");
    assert!(text.contains("look again"), "{text}");
    assert!(matches!(
      press(&mut modal, "Enter"),
      ModalResult::Run(Action::ShowUpdate)
    ));
  }
}
