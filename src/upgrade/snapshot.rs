//! The snapshot a runner writes before it execs its replacement, or for
//! its next start.
//!
//! A dekit reads the snapshots of its own `CURRENT_VERSION` and refuses
//! all others, older ones too: those tasks are then registered from the
//! config. A field added later keeps the version if it carries
//! `#[serde(default)]`, with a default equal to what was so before it.
//! Any other change (a field removed, renamed or meaning something else,
//! or an entry key no longer taken) raises it. Each type refuses unknown
//! fields, so a binary refuses what it does not know rather than drop it.
//! The header fields checked in `decode` never change meaning.
//!
//! `base`, `changes`, `run_spec`, and `config_base` hold entries as
//! dekit.yaml writes them, paths whole: free mappings parsed as
//! dekit.yaml is, with expressions already evaluated. What a task is
//! comes from its `base` and `changes` alone; the rest is what happened to
//! it.

use anyhow::{Context, bail};

use crate::kernel::{
  task_key::{TaskKey, TaskSpaceId},
  task_path::TaskPath,
};

pub const FORMAT: &str = "dekit-snapshot";
pub const CURRENT_VERSION: u32 = 2;

pub use v2::*;

pub mod v2 {
  use serde::{Deserialize, Serialize};

  #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
  #[serde(deny_unknown_fields)]
  pub struct Snapshot {
    pub format: String,
    pub version: u32,
    pub source_version: String,
    /// The runner's pid: the check must be its child, and only it resumes.
    pub pid: u32,
    pub runner: Runner,
    pub started_at: u64,
    pub lock_fd: i32,
    pub live_fd: i32,
    pub listener_fd: i32,
    pub next_task_id: usize,
    /// In list order.
    pub tasks: Vec<Task>,
    /// In list order; each is placed right after `after`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folders: Vec<Folder>,
    pub connections: Vec<Connection>,
    /// The config's entries as the runner last took them in
    /// (`crate::spec::Base`).
    pub config_base: Vec<crate::spec::BaseEntry>,
  }

  #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
  #[serde(deny_unknown_fields)]
  pub struct Runner {
    pub kind: String,
    pub root: String,
  }

  #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
  #[serde(deny_unknown_fields)]
  pub struct Task {
    pub id: usize,
    pub space: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub pinned: bool,
    pub state: TaskState,
    pub vetoed: bool,
    pub killed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub start_failed: bool,
    /// Idle after a stop that was given up on: the process outlived a
    /// hard kill.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stop_timed_out: bool,
    /// Started at the last save, and not pinned since: `up` starts it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub saved_pin: bool,
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_start_secs_ago: Option<u64>,
    /// Runs started.
    pub runs: u64,
    /// How the last run that ended did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<RunEnd>,
    /// Remaining stop-grace, backoff, or ready-timeout time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timer_ms: Option<u64>,
    /// What the task has from its entry and `defaults`
    /// (`crate::spec::Def`).
    pub base: crate::spec::TaskEntryYaml,
    /// What was changed here: its keys over those of `base`.
    #[serde(default, skip_serializing_if = "is_empty")]
    pub changes: crate::spec::TaskEntryYaml,
    /// All that the run under way started with, when the task was
    /// redefined since: the run goes on as it started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_spec: Option<crate::spec::TaskEntryYaml>,
    /// The config entry the task is written in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<crate::spec::Source>,
    pub process: ProcessTask,
  }

  fn is_empty(entry: &crate::spec::TaskEntryYaml) -> bool {
    entry.values.is_empty()
  }

  /// A folder (`crate::kernel::kernel_message::FolderDef`).
  #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
  #[serde(deny_unknown_fields)]
  pub struct Folder {
    pub id: usize,
    pub space: String,
    pub path: String,
    /// The id of the task or folder listed just before it in its space,
    /// if any: where it goes back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<usize>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub collapsed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<crate::spec::Source>,
  }

  #[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
  #[serde(deny_unknown_fields)]
  #[serde(tag = "state", rename_all = "snake_case")]
  pub enum TaskState {
    Idle {},
    Starting {},
    Running {},
    Ready {},
    Stopping {},
    /// The exit it backs off from.
    Backoff(ExitInfo),
    Done(ExitInfo),
    Exited(ExitInfo),
  }

  #[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
  #[serde(deny_unknown_fields)]
  pub struct ExitInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ready_timeout: bool,
  }

  /// `crate::kernel::task::RunEnd`.
  #[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
  #[serde(deny_unknown_fields)]
  pub struct RunEnd {
    pub run: u64,
    pub info: ExitInfo,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub asked: bool,
  }

  /// What a task carries over besides its definition.
  #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
  #[serde(deny_unknown_fields)]
  pub struct ProcessTask {
    /// The socket of an sd_notify check, once a run with the check
    /// started; inherited with the task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sd_notify: Option<SdNotifySocket>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<Instance>,
    pub screen: Screen,
  }

  impl ProcessTask {
    /// Of a task with no process and nothing on its screen.
    pub fn none() -> Self {
      let size = crate::task::task_screen::DEFAULT_SIZE;
      ProcessTask {
        sd_notify: None,
        instance: None,
        screen: crate::term::Screen::new(size, 0).snapshot(),
      }
    }
  }

  #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
  #[serde(deny_unknown_fields)]
  pub struct SdNotifySocket {
    pub path: String,
    pub fd: i32,
  }

  #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
  #[serde(deny_unknown_fields)]
  pub struct Instance {
    pub pid: u32,
    pub master_fd: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<ExitInfo>,
    pub stdout_eof: bool,
    pub ready_sent: bool,
    /// A stop was sent: no ready check runs.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stop_sent: bool,
    /// Base64: what was typed or pasted and the child has not taken yet.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub input: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_path: Option<String>,
  }

  #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
  #[serde(deny_unknown_fields)]
  pub struct Screen {
    pub grid: Grid,
    pub alt_grid: Grid,
    pub attrs: Attrs,
    pub saved_attrs: Attrs,
    /// The modes as bits: keypad 1, cursor keys 2, hidden cursor 4,
    /// alternate screen 8, bracketed paste 16, and from bit 8 the rest
    /// (`term::screen::Modes`), each set when it differs from power-on.
    /// Bits 5..8 are zero: an older binary read a byte, so a value that
    /// fits one is exactly a snapshot it can read.
    pub modes: u32,
    pub mouse_mode: String,
    pub mouse_encoding: String,
    pub g0: String,
    pub g1: String,
    #[serde(default = "ascii", skip_serializing_if = "is_ascii")]
    pub g2: String,
    #[serde(default = "ascii", skip_serializing_if = "is_ascii")]
    pub g3: String,
    /// G1 is in GL. Written as `gl == 1`.
    pub shift_out: bool,
    /// Which of G0..G3 is in GL.
    #[serde(default, skip_serializing_if = "is_default")]
    pub gl: u8,
    pub insert: bool,
    pub kitty_flags: Vec<u8>,
    pub alt_kitty_flags: Vec<u8>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub title_stack: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Active OSC 9;4 progress indicator, when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<ProgressSnapshot>,
    /// The hyperlink new cells belong to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<LinkSnapshot>,
    /// Cell size in pixels, as a client reported it; left out at the
    /// assumed default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell_pixels: Option<(u16, u16)>,
    /// OSC 10/11/12: the default foreground, background, and cursor
    /// colors a program set, as RGB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic_colors: Option<[Option<(u8, u8, u8)>; 3]>,
    /// Images programs transmitted (kitty graphics, sixel).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageSnapshot>,
    /// Base64: an escape sequence the parser had started but not finished.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pending_input: String,
    /// Cell attributes referenced by index from every row.
    pub attrs_table: Vec<Attrs>,
  }

  fn ascii() -> String {
    "ascii".to_string()
  }

  fn is_ascii(s: &String) -> bool {
    s == "ascii"
  }

  /// For `skip_serializing_if`: a value at its default is left out.
  fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
  }

  #[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
  #[serde(deny_unknown_fields)]
  pub struct ProgressSnapshot {
    pub state: ProgressStateSnapshot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<u8>,
  }

  #[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
  #[serde(rename_all = "snake_case")]
  pub enum ProgressStateSnapshot {
    Normal,
    Error,
    Indeterminate,
    Paused,
  }

  #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
  #[serde(deny_unknown_fields)]
  pub struct ImageSnapshot {
    pub id: u32,
    #[serde(default, skip_serializing_if = "is_default")]
    pub number: u32,
    /// Sent with neither id nor number, or drawn as sixel.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub anonymous: bool,
    /// 24 RGB, 32 RGBA, 100 PNG.
    pub format: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub zlib: bool,
    pub width: u32,
    pub height: u32,
    /// Base64, as transmitted.
    pub data: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frames: Vec<ImageFrameSnapshot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub controls: Vec<String>,
    /// When interleaved, the kind of each command in arrival order.
    /// Absent means all frames, then all controls (the legacy replay).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub order: Vec<ImageCommandKind>,
  }

  #[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
  #[serde(rename_all = "snake_case")]
  pub enum ImageCommandKind {
    Frame,
    Control,
  }

  #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
  #[serde(deny_unknown_fields)]
  pub struct ImageFrameSnapshot {
    pub control: String,
    pub format: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub zlib: bool,
    pub width: u32,
    pub height: u32,
    pub data: String,
  }

  #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
  #[serde(deny_unknown_fields)]
  pub struct RelativePlacementSnapshot {
    /// Parent image's id in `Screen::images`.
    pub image: u32,
    #[serde(default, skip_serializing_if = "is_default")]
    pub placement: u32,
    /// Snapshot-local index of the parent placement in `Grid::placements`,
    /// preserving exact identity across multiple anonymous placements.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_index: Option<usize>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub offset_cols: i32,
    #[serde(default, skip_serializing_if = "is_default")]
    pub offset_rows: i32,
  }

  #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
  #[serde(deny_unknown_fields)]
  pub struct PlacementSnapshot {
    /// The image's id in `Screen::images`.
    pub image: u32,
    #[serde(default, skip_serializing_if = "is_default")]
    pub id: u32,
    pub row: u64,
    pub col: u16,
    pub cols: u16,
    pub rows: u16,
    pub src: (u32, u32, u32, u32),
    pub offset: (u16, u16),
    #[serde(default, skip_serializing_if = "is_default")]
    pub z: i32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub virtual_: bool,
    /// Drawn into its cells (sixel): erased by writing over them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cells: bool,
    /// Relative placement parent (`P`/`Q`/`H`/`V`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relative: Option<RelativePlacementSnapshot>,
  }

  #[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
  #[serde(deny_unknown_fields)]
  pub struct LinkSnapshot {
    pub uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
  }

  #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
  #[serde(deny_unknown_fields)]
  pub struct Grid {
    pub width: u16,
    pub height: u16,
    pub pos: (u16, u16),
    pub saved_pos: (u16, u16),
    pub scroll_top: u16,
    pub scroll_bottom: u16,
    /// The scrollback rows (wrapped at `width`, oldest first) followed by
    /// the screen's rows: a reader takes the last `height` as the screen
    /// and the rest as history.
    pub rows: Vec<Row>,
    pub used_rows: u16,
    pub origin_mode: bool,
    pub saved_origin_mode: bool,
    pub scrollback_len: usize,
    pub scrollback_offset: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_pos: Option<(u16, u16)>,
    pub cursor_style: u8,
    /// Tab stops, when not the default every 8 columns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tabs: Option<Vec<u16>>,
    /// Left and right margins, when not the full width.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub margins: Option<(u16, u16)>,
    /// Rows ever scrolled off the top (the absolute row of row 0), kept
    /// while placements are anchored to it.
    #[serde(default, skip_serializing_if = "is_default")]
    pub row_base: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub placements: Vec<PlacementSnapshot>,
    /// `(image id, placement id)` pairs placeholder cells refer to, by
    /// slot.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub placeholder_slots: Vec<(u32, u32)>,
    /// Placeholder cells of the screen rows: `(row, col, slot, image
    /// row, image column)`. Their text is the placeholder character.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub image_cells: Vec<(u16, u16, u32, u16, u16)>,
  }

  /// One allocation per row, not per cell: scrollback is most of a
  /// snapshot.
  #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
  #[serde(deny_unknown_fields)]
  pub struct Row {
    /// The text of every cell, concatenated.
    pub text: String,
    /// Runs of `(chars, cells)`: that many cells, each holding that many
    /// chars of `text` (0 for an empty cell). Boundaries are stored, not
    /// recomputed, so decoding needs no Unicode tables.
    pub cells: Vec<(u32, u16)>,
    /// Runs of `(attrs_table index, cells)`.
    pub attrs: Vec<(usize, u16)>,
    pub wrapped: bool,
    pub size: u16,
    /// Columns that are padding before a wide character that wrapped,
    /// not text: an older binary read them as blanks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fillers: Vec<u16>,
  }

  #[derive(
    Clone, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize,
  )]
  #[serde(deny_unknown_fields)]
  pub struct Attrs {
    pub fg: Color,
    pub bg: Color,
    /// The style bits: bold 1, italic 2, underline 4, inverse 8, and
    /// above the byte an older binary read, dim 256, blink 512, hidden
    /// 1024, strikethrough 2048, overline 4096, then the underline shape
    /// in bits 13..15: a value that fits a byte is exactly what that
    /// binary can show.
    pub mode: u16,
    #[serde(default, skip_serializing_if = "is_default")]
    pub ul: Color,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<LinkSnapshot>,
  }

  #[derive(
    Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize,
  )]
  #[serde(deny_unknown_fields)]
  #[serde(rename_all = "snake_case")]
  pub enum Color {
    #[default]
    Default,
    Idx(u8),
    Rgb(u8, u8, u8),
  }

  #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
  #[serde(deny_unknown_fields)]
  pub struct Connection {
    pub fd: i32,
    /// None until the client's hello has arrived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hello: Option<Hello>,
    /// Base64: bytes read from the socket but not yet consumed. Starts at
    /// a frame boundary.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub buffered_input: String,
    /// Base64: bytes owed to the client, written first by the next image.
    /// May start in the middle of a frame.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub buffered_output: String,
    pub kind: ConnectionKind,
  }

  #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
  #[serde(deny_unknown_fields)]
  pub struct Hello {
    pub protocol: u32,
    pub version: String,
    pub app: String,
    #[serde(default)]
    pub features: Vec<String>,
  }

  #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
  #[serde(deny_unknown_fields)]
  #[serde(tag = "kind", rename_all = "snake_case")]
  pub enum ConnectionKind {
    Rpc {
      /// Request id of an `upgrade` awaiting its reply.
      #[serde(default, skip_serializing_if = "Option::is_none")]
      pending_upgrade: Option<u64>,
    },
    Attach {
      task: usize,
      width: u16,
      height: u16,
      until_exit: bool,
      /// The client terminal's capabilities, as sent with `attach`.
      #[serde(default, skip_serializing_if = "Option::is_none")]
      caps: Option<crate::protocol::TermCaps>,
      /// The size of a cell on the client's terminal, as it last said.
      #[serde(default, skip_serializing_if = "Option::is_none")]
      cell_pixels: Option<(u16, u16)>,
      /// The session's name, as `attach` gave it.
      #[serde(default, skip_serializing_if = "Option::is_none")]
      name: Option<String>,
      /// The session outlives its task; `task` is the last it showed.
      #[serde(default, skip_serializing_if = "std::ops::Not::not")]
      stay: bool,
    },
    /// A `wait` session: its set, what it waits for, and the time it had
    /// left. It goes on from the state the tasks are in.
    Wait {
      tasks: Vec<usize>,
      cond: WaitCond,
      #[serde(default, skip_serializing_if = "Option::is_none")]
      timeout_ms: Option<u64>,
    },
  }

  /// `crate::kernel::kernel_message::WaitCond`.
  #[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
  #[serde(rename_all = "snake_case")]
  pub enum WaitCond {
    Ready,
    Exit,
    Down,
  }
}

impl From<crate::kernel::kernel_message::WaitCond> for WaitCond {
  fn from(cond: crate::kernel::kernel_message::WaitCond) -> Self {
    use crate::kernel::kernel_message::WaitCond as Cond;
    match cond {
      Cond::Ready => WaitCond::Ready,
      Cond::Exit => WaitCond::Exit,
      Cond::Down => WaitCond::Down,
    }
  }
}

impl From<WaitCond> for crate::kernel::kernel_message::WaitCond {
  fn from(cond: WaitCond) -> Self {
    use crate::kernel::kernel_message::WaitCond as Cond;
    match cond {
      WaitCond::Ready => Cond::Ready,
      WaitCond::Exit => Cond::Exit,
      WaitCond::Down => Cond::Down,
    }
  }
}

impl From<crate::kernel::task::ExitInfo> for ExitInfo {
  fn from(info: crate::kernel::task::ExitInfo) -> Self {
    ExitInfo {
      code: info.code,
      signal: info.signal,
      ready_timeout: info.ready_timeout,
    }
  }
}

impl From<ExitInfo> for crate::kernel::task::ExitInfo {
  fn from(info: ExitInfo) -> Self {
    crate::kernel::task::ExitInfo {
      code: info.code,
      signal: info.signal,
      ready_timeout: info.ready_timeout,
    }
  }
}

impl From<crate::kernel::task::RunEnd> for RunEnd {
  fn from(end: crate::kernel::task::RunEnd) -> Self {
    RunEnd {
      run: end.run,
      info: end.info.into(),
      asked: end.asked,
    }
  }
}

impl From<RunEnd> for crate::kernel::task::RunEnd {
  fn from(end: RunEnd) -> Self {
    crate::kernel::task::RunEnd {
      run: end.run,
      info: end.info.into(),
      asked: end.asked,
    }
  }
}

impl Task {
  /// Where the task was, refused when its space or path does not read.
  pub fn key(&self) -> anyhow::Result<Option<TaskKey>> {
    let space = if self.space.is_empty() {
      TaskSpaceId::default_space()
    } else {
      TaskSpaceId::new(self.space.clone())
        .map_err(|err| anyhow::anyhow!("task {}: {err}", self.id))?
    };
    let Some(path) = &self.path else {
      return Ok(None);
    };
    let path = TaskPath::new(path.as_str())
      .map_err(|err| anyhow::anyhow!("task {}: {err}", self.id))?;
    Ok(Some(TaskKey::new(space, path)))
  }
}

impl Folder {
  /// The folder as saved, at `id`: refused when its space or path does
  /// not read.
  pub fn def(
    &self,
    id: crate::kernel::task::TaskId,
  ) -> anyhow::Result<crate::kernel::kernel_message::FolderDef> {
    use crate::kernel::kernel_message::{FolderDef, FolderSettings, Place};
    let space = if self.space.is_empty() {
      TaskSpaceId::default_space()
    } else {
      TaskSpaceId::new(self.space.clone()).map_err(anyhow::Error::msg)?
    };
    Ok(FolderDef {
      id,
      space,
      path: TaskPath::new(self.path.as_str())?,
      // Its place is held as the list has it.
      place: Place::Last,
      settings: FolderSettings {
        collapsed: self.collapsed,
        origin: self.origin.clone(),
      },
    })
  }
}

/// A task or folder of a snapshot.
#[derive(Clone, Copy, Debug)]
pub enum Listed<'a> {
  Task(&'a Task),
  Folder(&'a Folder),
}

impl Snapshot {
  /// The tasks and folders in list order: each folder right after what
  /// it was listed after, or first in its space.
  pub fn listed(&self) -> Vec<Listed<'_>> {
    let mut listed: Vec<Listed> = self.tasks.iter().map(Listed::Task).collect();
    for folder in &self.folders {
      let at = match folder.after {
        Some(after) => listed
          .iter()
          .position(|node| match node {
            Listed::Task(task) => task.id == after,
            Listed::Folder(folder) => folder.id == after,
          })
          .map(|i| i + 1),
        None => listed.iter().position(|node| match node {
          Listed::Task(task) => task.space == folder.space,
          Listed::Folder(other) => other.space == folder.space,
        }),
      };
      listed.insert(at.unwrap_or(listed.len()), Listed::Folder(folder));
    }
    listed
  }

  /// The tasks as the kernel saved them, by this binary, for `runner`:
  /// what a save writes. An upgrade adds what it hands over: the
  /// descriptors and the connections.
  pub fn new(
    runner: &crate::runner::RunnerSpec,
    kernel: crate::kernel::kernel_message::KernelSnapshot,
    config_base: &crate::spec::Base,
  ) -> Snapshot {
    Snapshot {
      format: FORMAT.to_string(),
      version: CURRENT_VERSION,
      source_version: env!("CARGO_PKG_VERSION").to_string(),
      pid: std::process::id(),
      runner: Runner {
        kind: runner.kind.as_str().to_string(),
        root: runner.root.to_string_lossy().into_owned(),
      },
      started_at: 0,
      lock_fd: -1,
      live_fd: -1,
      listener_fd: -1,
      next_task_id: kernel.next_task_id,
      tasks: kernel.tasks,
      folders: kernel.folders,
      connections: Vec::new(),
      config_base: config_base.saved(),
    }
  }
}

#[derive(Debug, serde::Deserialize)]
struct Header {
  format: String,
  version: u32,
  #[serde(default)]
  source_version: String,
}

/// Reads a snapshot of the current version.
pub fn decode(bytes: &[u8]) -> anyhow::Result<Snapshot> {
  let header: Header =
    serde_json::from_slice(bytes).context("unreadable snapshot header")?;
  if header.format != FORMAT {
    bail!("not a dekit snapshot (format '{}')", header.format);
  }
  if header.version != CURRENT_VERSION {
    let age = match header.version < CURRENT_VERSION {
      true => "older",
      false => "newer",
    };
    bail!(
      "snapshot version {}, written by dekit {}, is {age} than the one dekit \
       {} reads ({CURRENT_VERSION})",
      header.version,
      header.source_version,
      env!("CARGO_PKG_VERSION")
    );
  }
  serde_json::from_slice(bytes).with_context(|| {
    format!(
      "cannot read the snapshot written by dekit {} with dekit {}",
      header.source_version,
      env!("CARGO_PKG_VERSION")
    )
  })
}

#[cfg_attr(windows, allow(dead_code))]
pub fn encode(
  snapshot: &Snapshot,
  out: impl std::io::Write,
) -> anyhow::Result<()> {
  Ok(serde_json::to_writer(out, snapshot)?)
}

/// Every inherited descriptor the snapshot names.
#[cfg_attr(windows, allow(dead_code))]
pub fn fds(snapshot: &Snapshot) -> Vec<i32> {
  let mut fds = vec![snapshot.lock_fd, snapshot.live_fd, snapshot.listener_fd];
  for task in &snapshot.tasks {
    if let Some(instance) = &task.process.instance {
      fds.push(instance.master_fd);
    }
    if let Some(sd_notify) = &task.process.sd_notify {
      fds.push(sd_notify.fd);
    }
  }
  for conn in &snapshot.connections {
    fds.push(conn.fd);
  }
  fds
}

pub fn to_base64(bytes: &[u8]) -> String {
  use base64::Engine as _;
  base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub fn from_base64(text: &str) -> anyhow::Result<Vec<u8>> {
  use base64::Engine as _;
  Ok(base64::engine::general_purpose::STANDARD.decode(text)?)
}

#[cfg(test)]
mod tests {
  use super::*;

  /// A snapshot as this version writes it: read and written back
  /// unchanged.
  #[test]
  fn golden_v2_round_trips() {
    for bytes in [
      &include_bytes!("fixtures/v2.json")[..],
      &include_bytes!("fixtures/v2-orchestration.json")[..],
      &include_bytes!("fixtures/v2-definitions.json")[..],
    ] {
      let snapshot = decode(bytes).unwrap();
      let fixture: serde_json::Value = serde_json::from_slice(bytes).unwrap();
      assert_eq!(serde_json::to_value(&snapshot).unwrap(), fixture);
    }
    let snapshot = decode(include_bytes!("fixtures/v2.json")).unwrap();
    assert_eq!(snapshot.connections.len(), 3);
    // Frozen before the client's hello arrived.
    assert_eq!(snapshot.connections[2].hello, None);
  }

  /// Every object in the fixture, as a path of keys and indexes.
  fn objects(
    value: &serde_json::Value,
    path: Vec<String>,
    out: &mut Vec<Vec<String>>,
  ) {
    match value {
      serde_json::Value::Object(map) => {
        out.push(path.clone());
        for (key, value) in map {
          let mut path = path.clone();
          path.push(key.clone());
          objects(value, path, out);
        }
      }
      serde_json::Value::Array(items) => {
        for (i, item) in items.iter().enumerate() {
          let mut path = path.clone();
          path.push(i.to_string());
          objects(item, path, out);
        }
      }
      _ => (),
    }
  }

  fn at_path<'a>(
    value: &'a mut serde_json::Value,
    path: &[String],
  ) -> &'a mut serde_json::Value {
    let mut cur = value;
    for key in path {
      cur = match cur {
        serde_json::Value::Object(map) => map.get_mut(key).unwrap(),
        serde_json::Value::Array(items) => {
          &mut items[key.parse::<usize>().unwrap()]
        }
        _ => unreachable!(),
      };
    }
    cur
  }

  /// A newer binary's field, unknown here, is refused wherever it is.
  #[test]
  fn unknown_field_is_refused_everywhere() {
    for bytes in [
      &include_bytes!("fixtures/v2.json")[..],
      &include_bytes!("fixtures/v2-orchestration.json")[..],
    ] {
      let fixture: serde_json::Value = serde_json::from_slice(bytes).unwrap();
      let mut paths = Vec::new();
      objects(&fixture, Vec::new(), &mut paths);
      // An entry is read as dekit.yaml is, not here.
      paths
        .retain(|path| !path.iter().any(|key| key == "spec" || key == "base"));
      assert!(paths.len() > 20, "{}", paths.len());
      for path in paths {
        let mut planted = fixture.clone();
        at_path(&mut planted, &path)
          .as_object_mut()
          .unwrap()
          .insert("from_the_future".to_string(), serde_json::json!(1));
        let err = decode(&serde_json::to_vec(&planted).unwrap())
          .err()
          .unwrap_or_else(|| panic!("accepted an unknown field at {path:?}"))
          .to_string();
        assert!(err.contains("written by dekit 0.12.0"), "{err}");
      }
    }
  }

  /// A task keeps what is set here over its base, what its run started
  /// with, and its entry.
  #[test]
  fn a_task_keeps_its_definitions_and_its_entry() {
    let bytes = include_bytes!("fixtures/v2-definitions.json");
    let snapshot = decode(bytes).unwrap();
    let mut tasks = snapshot.tasks.iter();
    let web = tasks.find(|t| t.path.as_deref() == Some("web")).unwrap();
    let argv = |words: &[&str]| {
      let words = words.iter().map(|word| word.to_string());
      Some(words.collect::<Vec<_>>())
    };
    assert_eq!(web.changes.argv(), argv(&["npm", "run", "dev"]));
    assert_eq!(web.base.argv(), argv(&["npm", "start"]));
    let run = web.run_spec.as_ref().unwrap();
    assert_eq!(run.argv(), argv(&["npm", "start"]));
    assert_eq!(web.origin.as_ref().map(|o| o.key.as_str()), Some("web"));
    let keys: Vec<(&str, &str)> = snapshot
      .config_base
      .iter()
      .map(|e| (e.source.file.as_str(), e.source.mount.as_str()))
      .collect();
    assert_eq!(keys, [("dekit.yaml", ""), ("web/tasks.yaml", "web")]);
  }

  #[test]
  fn an_sd_notify_socket_is_inherited_with_its_task() {
    let mut snapshot = decode(include_bytes!("fixtures/v2.json")).unwrap();
    assert!(!fds(&snapshot).contains(&42));
    let process = &mut snapshot.tasks[0].process;
    assert_eq!(process.sd_notify, None);
    let sd_notify = SdNotifySocket {
      path: "/run/user/1/dekit/x.sd_notify/3.sock".to_string(),
      fd: 42,
    };
    process.sd_notify = Some(sd_notify.clone());
    assert!(fds(&snapshot).contains(&42));
    let json = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(
      json["tasks"][0]["process"]["sd_notify"],
      serde_json::json!({"path": sd_notify.path, "fd": 42})
    );
    let back = decode(&serde_json::to_vec(&json).unwrap()).unwrap();
    assert_eq!(back.tasks[0].process.sd_notify, Some(sd_notify));
  }

  /// A carried wait is its set, what it waits for, and the time it had
  /// left; a task's given-up stop is written only when there is one.
  #[test]
  fn wait_connection_and_stop_timed_out_round_trip() {
    let kind = super::v2::ConnectionKind::Wait {
      tasks: vec![3, 7],
      cond: super::v2::WaitCond::Down,
      timeout_ms: Some(1500),
    };
    let json = serde_json::to_string(&kind).unwrap();
    assert_eq!(
      json,
      r#"{"kind":"wait","tasks":[3,7],"cond":"down","timeout_ms":1500}"#
    );
    assert_eq!(
      serde_json::from_str::<super::v2::ConnectionKind>(&json).unwrap(),
      kind
    );

    let mut snapshot = decode(include_bytes!("fixtures/v2.json")).unwrap();
    let mut encoded = Vec::new();
    encode(&snapshot, &mut encoded).unwrap();
    assert!(!String::from_utf8_lossy(&encoded).contains("stop_timed_out"));
    snapshot.tasks[0].stop_timed_out = true;
    let mut encoded = Vec::new();
    encode(&snapshot, &mut encoded).unwrap();
    assert_eq!(decode(&encoded).unwrap(), snapshot);
  }

  /// `atch2`: the carried attach connection keeps what the client said
  /// of its terminal, and says nothing new when it said nothing.
  #[test]
  fn attach_connection_carries_caps_and_cell_size() {
    let kind = super::v2::ConnectionKind::Attach {
      task: 3,
      width: 80,
      height: 24,
      until_exit: false,
      caps: Some(crate::protocol::TermCaps::full()),
      cell_pixels: Some((10, 20)),
      name: Some("ide".to_string()),
      stay: true,
    };
    let json = serde_json::to_string(&kind).unwrap();
    assert!(json.contains(r#""cell_pixels":[10,20]"#), "{json}");
    assert!(json.contains(r#""caps":{"colors":"true-color""#), "{json}");
    assert!(json.contains(r#""name":"ide","stay":true"#), "{json}");
    assert_eq!(
      serde_json::from_str::<super::v2::ConnectionKind>(&json).unwrap(),
      kind
    );
    let plain = super::v2::ConnectionKind::Attach {
      task: 3,
      width: 80,
      height: 24,
      until_exit: false,
      caps: None,
      cell_pixels: None,
      name: None,
      stay: false,
    };
    assert_eq!(
      serde_json::to_string(&plain).unwrap(),
      r#"{"kind":"attach","task":3,"width":80,"height":24,"until_exit":false}"#
    );
  }

  #[test]
  fn another_version_is_refused() {
    for (version, age) in [(1, "older"), (999, "newer")] {
      let header = format!(
        r#"{{"format":"{FORMAT}","version":{version},"source_version":"0.11.0"}}"#
      );
      let err = decode(header.as_bytes()).unwrap_err().to_string();
      assert!(
        err.contains(&format!(
          "version {version}, written by dekit 0.11.0, is {age}"
        )),
        "{err}"
      );
    }
  }

  #[test]
  fn other_format_is_refused() {
    let err = decode(br#"{"format":"json","version":1}"#)
      .unwrap_err()
      .to_string();
    assert!(err.contains("not a dekit snapshot"), "{err}");
  }

  /// Folders go back right after what they were listed after, or first
  /// in their space; they read back as written.
  #[test]
  fn folders_go_back_where_they_were_listed() {
    let mut snapshot = decode(include_bytes!("fixtures/v2.json")).unwrap();
    assert_eq!(snapshot.tasks[0].id, 2);
    let folder = |id, path: &str, after| Folder {
      id,
      space: String::new(),
      path: path.to_string(),
      after,
      collapsed: false,
      origin: None,
    };
    snapshot.folders = vec![
      folder(100, "a", None),
      folder(101, "b", Some(2)),
      folder(102, "b/c", Some(101)),
    ];
    let listed: Vec<String> = snapshot
      .listed()
      .iter()
      .map(|node| match node {
        Listed::Task(task) => task.id.to_string(),
        Listed::Folder(folder) => format!("{}/", folder.path),
      })
      .collect();
    assert_eq!(listed, ["a/", "2", "b/", "b/c/"]);
    let json = serde_json::to_vec(&snapshot).unwrap();
    assert_eq!(decode(&json).unwrap(), snapshot);
  }
}
