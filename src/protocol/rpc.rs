use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::command::Command;
use crate::kernel::task::TaskId;
use crate::protocol::caps::TermCaps;
use crate::protocol::ctl::{GeometryParams, RpcError, codes};
use crate::target::Target;

/// Task and runner mutations travel as one `command` method whose params
/// are a `Command` verbatim; queries, screen attachment, and what acts on
/// views (`view_switch`, `view_detach`) are methods of their own.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum RpcRequest {
  Command(Command),
  Ls {
    /// Defaults to every task in the default space (`**`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target: Option<Target>,
  },
  /// Explain why one task is (not) running.
  Why {
    target: Target,
  },
  /// The current screen of one task, rendered as ANSI text.
  Screen {
    target: Target,
  },
  /// Attach to one task's screen for the rest of the connection.
  Attach {
    target: Target,
    /// The client's size in cells and, with `atch2`, the size of a cell
    /// in pixels when it measured one; later values come with `resize`.
    #[serde(flatten)]
    geometry: GeometryParams,
    /// End the session (`task_exited` bye) when the task's execution
    /// finishes; the foreground `run` verb sets this.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    until_exit: bool,
    /// What the client's terminal can show, as the client measured it.
    /// Absent from an older client: the painter assumes a plain
    /// true-color terminal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    caps: Option<TermCaps>,
    /// Makes the session a view, which `view_switch` and `view_detach`
    /// find by this name: unique on the runner, letters, digits, `.`, `_` and `-`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    /// Keep the session when the task is removed: the client keeps its
    /// last screen until the session is switched or detached.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    stay: bool,
  },
  /// Show `target` in the view `name` instead of what it shows; answered
  /// ahead of the paint.
  ViewSwitch {
    name: String,
    target: Target,
  },
  /// End the view `name` as its own detach would.
  ViewDetach {
    name: String,
  },
  /// The views and the task each shows.
  Views {},
  /// Merge the config on disk into the tasks: with `apply`, carry out
  /// the default choices, or with `plan` the choices
  /// it makes; either way, answer with the plan.
  Reload {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    apply: bool,
    /// A plan a dry `reload` answered, with its changes taken or not: what
    /// the plan made now takes of each it lists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plan: Option<Value>,
  },
  /// What the tasks have otherwise than the config as last loaded, the
  /// values of variables with it.
  TasksDiff {},
  /// What of that can be written to dekit.yaml: tasks added, removed,
  /// moved, and changed, and their order. With `plan`, one such a request answered,
  /// writes what it takes.
  TasksSave {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plan: Option<Value>,
  },
  /// `ls` kept current for the rest of the connection (feature `watch`).
  Watch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target: Option<Target>,
  },
  /// What a task added now has where its entry says nothing.
  Defaults {},
  /// Wait until tasks meet a condition, for the rest of the connection:
  /// `target` observes the tasks it matches; `command` carries out a
  /// verb, then waits on what it acted on, for what the verb implies.
  /// One of the two is given; `for` only with `target`.
  Wait {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target: Option<Target>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    command: Option<Command>,
    #[serde(default, rename = "for", skip_serializing_if = "Option::is_none")]
    wait_for: Option<WaitFor>,
    /// None waits for as long as it takes; 0 checks once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timeout_ms: Option<u64>,
  },
  /// What tasks logged: the last `lines` records of the tasks `targets`
  /// match (all of them by default), from `since_ms` ago on. With
  /// `follow`, the connection then carries new records for the rest of
  /// it, as the set changes. `after_seq` continues a response that set
  /// `more`.
  Logs {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    targets: Vec<Target>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    follow: bool,
    /// None is every record kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lines: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    since_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    after_seq: Option<u64>,
  },
  /// Replace the runner live with the given binary.
  /// The reply comes from the new binary after activation, as
  /// `{version}`; `unsupported` where live replacement is not available,
  /// `busy` while one is in progress.
  Upgrade {
    binary: String,
  },
}

/// Gate for `from_wire`: methods not listed here are `unknown_method`
/// instead of `invalid_params`. Kept in sync with the enum by tests.
const METHODS: &[&str] = &[
  "command",
  "ls",
  "why",
  "screen",
  "attach",
  "reload",
  "upgrade",
  "wait",
  "logs",
  "watch",
  "defaults",
  "tasks_diff",
  "tasks_save",
  "view_switch",
  "view_detach",
  "views",
];

impl RpcRequest {
  pub fn to_wire(&self) -> (String, Value) {
    let value = serde_json::to_value(self).expect("serialize request");
    let Value::Object(mut map) = value else {
      unreachable!("requests serialize to objects")
    };
    let Some(Value::String(method)) = map.remove("method") else {
      unreachable!("requests carry a method tag")
    };
    let params = match map.remove("params") {
      Some(Value::Object(fields)) if fields.is_empty() => Value::Null,
      Some(params) => params,
      None => Value::Null,
    };
    (method, params)
  }

  pub fn from_wire(
    method: &str,
    params: Value,
  ) -> Result<RpcRequest, RpcError> {
    if !METHODS.contains(&method) {
      return Err(RpcError::new(
        codes::UNKNOWN_METHOD,
        format!("unknown method '{method}'"),
      ));
    }
    let params = match params {
      Value::Null => Value::Object(serde_json::Map::new()),
      params => params,
    };
    // dekit 0.11 adds a copy this way: with `defaults` laid under it, it
    // would not be the task it was made from.
    if params["command"] == "add" && params["defaults"] == false {
      let message = "this console is of another dekit version; open it again";
      return Err(RpcError::new(codes::INVALID_PARAMS, message));
    }
    let mut wire = serde_json::Map::new();
    wire.insert("method".to_string(), method.into());
    wire.insert("params".to_string(), params);
    serde_json::from_value(Value::Object(wire))
      .map_err(|err| RpcError::new(codes::INVALID_PARAMS, err.to_string()))
  }
}

pub fn ok_result() -> Value {
  json!({})
}

/// Result of a task-directed command: how many tasks it acted on. Zero
/// is a normal outcome (the target matched nothing), not an error, so the
/// client can decide how to report it.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ActResult {
  pub matched: usize,
}

/// Result of `quit`: the runner exits within this, having stopped each
/// task (grace, then hard kill) and saved them if asked.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct QuitResult {
  pub stop_within_ms: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TaskListResult {
  pub tasks: Vec<RpcTaskInfo>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DefaultsResult {
  pub defaults: crate::spec::TaskEntryYaml,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ScreenResult {
  pub screen: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ViewsResult {
  pub views: Vec<RpcView>,
}

/// A view: a named attach session.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RpcView {
  pub name: String,
  /// What it shows; absent once that task was removed (`stay`).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub task: Option<RpcTaskRef>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RpcTaskRef {
  pub id: TaskId,
  pub path: String,
}

/// A task's lifecycle state on the wire: a stable token, plus the exit
/// detail for `done`/`exited`/`backoff`. `state` is one of `idle`,
/// `starting`, `running`, `ready`, `stopping`, `backoff`, `done`,
/// `exited`. `reason` says why dekit ended it: `ready_timeout` (not ready
/// in time), or on an idle task `kill_timeout` (its stop was given up
/// on: the process outlived a hard kill).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RpcState {
  pub state: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub exit_code: Option<i32>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub signal: Option<i32>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub reason: Option<String>,
  /// Started, or needed by a started task: an idle one waits on its
  /// deps, and the kernel runs it once they are ready.
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub wanted: bool,
  /// The kernel will run it, or keep it running, without anyone acting;
  /// a wanted idle task that is not waits on a dep that won't get ready.
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub live: bool,
}

/// `path` is the space-qualified target of the task (`@space/path`),
/// or `<task:id>` for a task without one.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RpcTaskInfo {
  pub id: TaskId,
  pub path: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub label: Option<String>,
  /// `service` or `job`; absent from an older runner.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub kind: Option<String>,
  #[serde(flatten)]
  pub state: RpcState,
  /// Its definition, as dekit.yaml writes an entry; absent for a task
  /// not made from one, and from an older runner.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub spec: Option<crate::spec::TaskEntryYaml>,
  /// What was changed here: what `update` gives in place of it. Absent,
  /// as `base` is, when nothing was.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub changes: Option<crate::spec::TaskEntryYaml>,
  /// What it has without that: what its config entry and `defaults` say.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub base: Option<crate::spec::TaskEntryYaml>,
  /// The config entry it is written in; absent for the runner's own.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub origin: Option<crate::spec::Source>,
  /// Active OSC 9;4 progress indicator, when set.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub progress: Option<RpcProgress>,
  /// Runs started: the current or last one's number; absent before the
  /// first.
  #[serde(default, skip_serializing_if = "is_zero")]
  pub run: u64,
  /// How the last run that ended did; it outlives restarts.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub last: Option<RpcRunEnd>,
}

fn is_zero(n: &u64) -> bool {
  *n == 0
}

/// How a run ended, and params of a watch session's `task-exit` with the
/// task's `id`. `cause` is absent when it ended on its own: `stop` when
/// it was asked to (stop, kill, restart, quit, or its deps let go),
/// `ready_timeout` when it was stopped for not getting ready in time.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RpcRunEnd {
  pub run: u64,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub exit_code: Option<i32>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub signal: Option<i32>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub cause: Option<RpcExitCause>,
}

impl RpcRunEnd {
  /// It was asked to stop.
  pub fn asked(&self) -> bool {
    self.cause == Some(RpcExitCause::Stop)
  }

  /// Exited with 0 and not stopped for not getting ready.
  pub fn ok(&self) -> bool {
    self.exit_code == Some(0) && self.cause != Some(RpcExitCause::ReadyTimeout)
  }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RpcExitCause {
  Stop,
  ReadyTimeout,
}

/// Progress state of a task on the wire (OSC 9;4).
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RpcProgressState {
  Normal,
  Error,
  Indeterminate,
  Paused,
}

/// Progress indicator of a task on the wire.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RpcProgress {
  pub state: RpcProgressState,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub value: Option<u8>,
}

impl From<crate::term::Progress> for RpcProgress {
  fn from(progress: crate::term::Progress) -> Self {
    use crate::term::Progress;
    match progress {
      Progress::Normal(v) => RpcProgress {
        state: RpcProgressState::Normal,
        value: Some(v),
      },
      Progress::Error(v) => RpcProgress {
        state: RpcProgressState::Error,
        value: v,
      },
      Progress::Indeterminate => RpcProgress {
        state: RpcProgressState::Indeterminate,
        value: None,
      },
      Progress::Paused(v) => RpcProgress {
        state: RpcProgressState::Paused,
        value: v,
      },
    }
  }
}

impl From<RpcProgress> for crate::term::Progress {
  fn from(progress: RpcProgress) -> Self {
    use crate::term::Progress;
    let clamped = progress.value.map(|v| v.min(100));
    match progress.state {
      RpcProgressState::Normal => Progress::Normal(clamped.unwrap_or(0)),
      RpcProgressState::Error => Progress::Error(clamped),
      RpcProgressState::Indeterminate => Progress::Indeterminate,
      RpcProgressState::Paused => Progress::Paused(clamped),
    }
  }
}

/// What a `wait` on a target waits for; a command's verb implies its own.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitFor {
  /// Ready, or done for a job.
  Ready,
  /// No process, and won't start again by itself; the last run is
  /// judged.
  Exit,
}

/// Feature `wait`: the server takes the `wait` method.
pub const FEATURE_WAIT: &str = "wait";

/// Events of a wait session, server to client. `task-changed` and
/// `task-removed` carry one task each.
pub const EVENT_TASKS: &str = "tasks";
pub const EVENT_TASK_CHANGED: &str = "task-changed";
pub const EVENT_TASK_REMOVED: &str = "task-removed";
pub const EVENT_WAIT_DONE: &str = "wait-done";

/// How a wait ended.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitOutcome {
  Met,
  Failed,
  /// `timeout_ms` ran out with tasks still pending.
  Timeout,
}

/// Where a task stands in a wait.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitMark {
  Pending,
  Met,
  Failed,
}

impl From<crate::kernel::kernel_message::WaitMark> for WaitMark {
  fn from(mark: crate::kernel::kernel_message::WaitMark) -> Self {
    use crate::kernel::kernel_message::WaitMark as Mark;
    match mark {
      Mark::Pending => WaitMark::Pending,
      Mark::Met => WaitMark::Met,
      Mark::Failed => WaitMark::Failed,
    }
  }
}

/// A task of a wait's set: its task-info, where it stands, and for a
/// failed one why.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RpcWaitTask {
  #[serde(flatten)]
  pub info: RpcTaskInfo,
  pub wait: WaitMark,
  /// The task at the root of a failure that came from a dep.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub blocked_by: Option<String>,
  /// Removed while waited on; the rest is how it last was.
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub removed: bool,
  /// Why it is (not) running, as `why` answers, when it failed; in
  /// `wait-done` only.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub why: Option<RpcWhy>,
}

/// Params of `tasks`: the wait's set as it is, in list order.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WaitTasksEvent {
  pub tasks: Vec<RpcWaitTask>,
}

/// Params of `wait-done`, the session's last event: how the wait ended,
/// and `tasks` the set as it ended. `quitting`: the runner is stopping,
/// so nothing is wanted any more.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WaitDoneEvent {
  pub wait: WaitOutcome,
  pub tasks: Vec<RpcWaitTask>,
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub quitting: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RpcWhy {
  pub id: TaskId,
  pub path: String,
  #[serde(flatten)]
  pub state: RpcState,
  pub supported: bool,
  pub vetoed: bool,
  pub pinned: bool,
  /// Started at the last `down`; `up` starts it again.
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub saved_pin: bool,
  pub required_by: Vec<String>,
  pub deps: Vec<RpcWhyDep>,
  pub attempts: u32,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RpcWhyDep {
  pub path: String,
  #[serde(flatten)]
  pub state: RpcState,
  pub satisfied: bool,
}

/// Feature `watch`: the server takes the `watch` method.
pub const FEATURE_WATCH: &str = "watch";
/// Events of a watch session, server to client, beside `tasks` and
/// `task-removed`: a task or a folder, new or as it is now, and where it
/// is listed.
pub const EVENT_TASK: &str = "task";
pub const EVENT_FOLDER: &str = "folder";
pub const EVENT_CONFIG_CHANGED: &str = "config-changed";
pub const EVENT_TASK_BELL: &str = "task-bell";
pub const EVENT_TASK_NOTIFY: &str = "task-notify";
pub const EVENT_TASK_PROGRESS: &str = "task-progress";
pub const EVENT_TASK_START: &str = "task-start";
pub const EVENT_TASK_READY: &str = "task-ready";
pub const EVENT_TASK_EXIT: &str = "task-exit";

/// Params of a watch session's `tasks`: the selected tasks as `ls`
/// answers them, and the folders among them, each with what it is listed
/// right after.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct WatchTasksEvent {
  pub tasks: Vec<RpcListed>,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub folders: Vec<RpcFolder>,
}

/// A task as a watch lists it, and params of `task`: its task-info, and
/// the id of the task or folder listed right before it, absent when it
/// is listed first.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RpcListed {
  #[serde(flatten)]
  pub info: RpcTaskInfo,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub after: Option<TaskId>,
}

/// Params of `folder`, and a folder of `tasks`: a node of the list that
/// holds the tasks under its path. `collapsed` is how it starts out.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RpcFolder {
  pub id: TaskId,
  pub path: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub after: Option<TaskId>,
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub collapsed: bool,
}

/// Params of a watch session's `task-removed`: a task or folder gone.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TaskRemovedEvent {
  pub id: TaskId,
}

/// Params of a watch session's `task-bell`: a task's terminal signalled
/// (bell or attention request).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TaskBellEvent {
  pub id: TaskId,
}

/// Params of a watch session's `task-notify`: a task's terminal sent a
/// desktop notification.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TaskNotifyEvent {
  pub id: TaskId,
  #[serde(flatten)]
  pub notify: crate::protocol::ctl::NotifyEvent,
}

/// Params of a watch session's `task-start` and `task-ready`: run `run`
/// of a task started, or got ready.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TaskRunEvent {
  pub id: TaskId,
  pub run: u64,
}

/// Params of a watch session's `task-exit`: a task's run ended.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TaskExitEvent {
  pub id: TaskId,
  #[serde(flatten)]
  pub end: RpcRunEnd,
}

/// Params of a watch session's `task-progress`: a task's OSC 9;4 progress
/// changed (`progress` absent when cleared).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TaskProgressEvent {
  pub id: TaskId,
  #[serde(flatten, default, skip_serializing_if = "Option::is_none")]
  pub progress: Option<RpcProgress>,
}

/// Feature `logs`: the server takes the `logs` method.
pub const FEATURE_LOGS: &str = "logs";

/// Feature `views`: the server takes `name` and `stay` on `attach`, and
/// the `view_switch`, `view_detach` and `views` methods.
pub const FEATURE_VIEWS: &str = "views";

/// Event of a `logs` session with `follow`, server to client.
pub const EVENT_LOGS: &str = "logs";

/// Result of `logs`, and params of its `logs` events: records in the
/// order they were logged. The result also names the tasks read, in list
/// order.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct LogsResult {
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub tasks: Vec<String>,
  pub records: Vec<RpcLogRecord>,
  /// More records follow what fit in one frame: ask again with
  /// `after_seq` set to the last record's `seq`.
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub more: bool,
}

/// One record of a task's log. `seq` orders records across the runner's
/// tasks; `time_ms` is when it was logged, in ms since the Unix epoch.
/// Both are absent from an `open` line (a snapshot's line under way) and
/// from `dropped`. `task` is the task's path, as `path` in task-info.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RpcLogRecord {
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub seq: Option<u64>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub time_ms: Option<u64>,
  pub task: String,
  #[serde(flatten)]
  pub kind: RpcLogKind,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RpcLogKind {
  Line {
    text: String,
  },
  /// The line the task is writing, not logged yet.
  Open {
    text: String,
  },
  Started,
  Exited {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    signal: Option<i32>,
  },
  /// A follower fell behind: this many of the task's records were
  /// dropped before it read them.
  Dropped {
    count: u64,
  },
}

/// Result of `upgrade`, from the binary that took over.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct UpgradeResult {
  pub version: String,
}

#[cfg(test)]
mod tests {
  use crate::term::{Geometry, Size};

  use super::*;

  /// Every method and every command is in the requests page.
  #[test]
  fn the_requests_page_names_every_method_and_command() {
    // CRLF on a Windows checkout.
    let page = include_str!("../docs/rpc/requests.md").replace("\r\n", "\n");
    for method in METHODS {
      assert!(page.contains(&format!("- cmd: {method}\n")), "{method}");
    }
    let commands = [
      Command::Batch {
        commands: Vec::new(),
      },
      Command::Down,
      Command::Quit,
      Command::Up,
      Command::Start {
        target: Target::glob("a"),
      },
      Command::Stop {
        target: Target::glob("a"),
      },
      Command::Kill {
        target: Target::glob("a"),
      },
      Command::Veto {
        target: Target::glob("a"),
      },
      Command::Restart {
        target: Target::glob("a"),
      },
      Command::ForceRestart {
        target: Target::glob("a"),
      },
      Command::Add {
        target: Target::glob("a"),
        spec: Default::default(),
        place: Default::default(),
        start: true,
      },
      Command::Update {
        target: Target::glob("a"),
        changes: Default::default(),
        was: None,
        restart: false,
      },
      Command::Move {
        target: Target::glob("a"),
        to: None,
        place: Default::default(),
      },
      Command::Remove {
        target: Target::glob("a"),
      },
      Command::Rename {
        target: Target::glob("a"),
        name: String::new(),
      },
      Command::Duplicate {
        target: Target::glob("a"),
        name: None,
        path: None,
        changes: None,
        start: true,
      },
    ];
    for command in &commands {
      // A new command fails here until it is listed above.
      match command {
        Command::Batch { .. }
        | Command::Down
        | Command::Quit
        | Command::Up
        | Command::Start { .. }
        | Command::Stop { .. }
        | Command::Kill { .. }
        | Command::Veto { .. }
        | Command::Restart { .. }
        | Command::ForceRestart { .. }
        | Command::Add { .. }
        | Command::Update { .. }
        | Command::Move { .. }
        | Command::Remove { .. }
        | Command::Rename { .. }
        | Command::Duplicate { .. } => (),
      }
      let json = serde_json::to_value(command).unwrap();
      let tag = json["command"].as_str().unwrap();
      assert!(page.contains(&format!("`{tag}")), "{tag}");
    }
  }

  /// What `reload` replies is wire API: its shape is pinned here.
  fn samples() -> Vec<RpcRequest> {
    vec![
      RpcRequest::Command(Command::Start {
        target: Target::glob("web"),
      }),
      RpcRequest::Command(Command::Add {
        target: Target::glob("api"),
        spec: serde_yaml::from_str(
          "{cmd: [./api], cwd: /repo, deps: [db], tags: [backend]}",
        )
        .unwrap(),
        place: Default::default(),
        start: true,
      }),
      RpcRequest::Command(Command::Down),
      RpcRequest::Reload {
        apply: true,
        plan: None,
      },
      RpcRequest::Command(Command::Quit),
      RpcRequest::Ls { target: None },
      RpcRequest::Ls {
        target: Some(Target::glob("services/*")),
      },
      RpcRequest::Why {
        target: Target::glob("web"),
      },
      RpcRequest::Screen {
        target: Target::Id(TaskId(3)),
      },
      RpcRequest::Attach {
        target: "@dekit/console".parse().unwrap(),
        geometry: GeometryParams::of(Geometry::cells(80, 24)),
        until_exit: false,
        caps: None,
        name: None,
        stay: false,
      },
      RpcRequest::Attach {
        target: Target::glob("web/dev"),
        geometry: GeometryParams::of(Geometry::cells(80, 24)),
        until_exit: true,
        caps: None,
        name: None,
        stay: false,
      },
      RpcRequest::Attach {
        target: Target::glob("web/dev"),
        geometry: GeometryParams::of(Geometry {
          size: Size {
            width: 80,
            height: 24,
          },
          cell_pixels: Some((10, 20)),
        }),
        until_exit: false,
        caps: Some(TermCaps::full()),
        name: None,
        stay: false,
      },
      RpcRequest::Upgrade {
        binary: "/opt/dekit/bin/dekit".to_string(),
      },
      RpcRequest::Command(Command::Up),
      RpcRequest::Wait {
        target: Some(Target::glob("**")),
        command: None,
        wait_for: None,
        timeout_ms: Some(0),
      },
      RpcRequest::Wait {
        target: Some(Target::tag("ci")),
        command: None,
        wait_for: Some(WaitFor::Exit),
        timeout_ms: None,
      },
      RpcRequest::Wait {
        target: None,
        command: Some(Command::Restart {
          target: Target::glob("api"),
        }),
        wait_for: None,
        timeout_ms: Some(90_000),
      },
      RpcRequest::Logs {
        targets: Vec::new(),
        follow: false,
        lines: Some(100),
        since_ms: None,
        after_seq: None,
      },
      RpcRequest::Logs {
        targets: vec![Target::glob("web/*"), Target::tag("db")],
        follow: true,
        lines: None,
        since_ms: Some(600_000),
        after_seq: None,
      },
      RpcRequest::Logs {
        targets: vec![Target::glob("web")],
        follow: false,
        lines: Some(50),
        since_ms: None,
        after_seq: Some(42),
      },
      RpcRequest::Defaults {},
      RpcRequest::Watch { target: None },
      RpcRequest::Watch {
        target: Some(Target::glob("web/*")),
      },
      RpcRequest::Reload {
        apply: true,
        plan: Some(
          json!({"changes": [{"kind": "removed", "path": "old", "apply": false}]}),
        ),
      },
      RpcRequest::TasksDiff {},
      RpcRequest::TasksSave { plan: None },
      RpcRequest::Attach {
        target: Target::glob("web/dev"),
        geometry: GeometryParams::of(Geometry::cells(80, 24)),
        until_exit: false,
        caps: None,
        name: Some("ide".to_string()),
        stay: true,
      },
      RpcRequest::ViewSwitch {
        name: "ide".to_string(),
        target: Target::glob("api"),
      },
      RpcRequest::ViewDetach {
        name: "ide".to_string(),
      },
      RpcRequest::Views {},
    ]
  }

  /// Append-only: method names and param shapes are wire API.
  #[test]
  fn golden_methods_encode_exactly() {
    let expected = [
      ("command", r#"{"command":"start","target":"web"}"#),
      (
        "command",
        r#"{"command":"add","spec":{"cmd":["./api"],"cwd":"/repo","deps":["db"],"tags":["backend"]},"target":"api"}"#,
      ),
      ("command", r#"{"command":"down"}"#),
      ("reload", r#"{"apply":true}"#),
      ("command", r#"{"command":"quit"}"#),
      ("ls", r#"null"#),
      ("ls", r#"{"target":"services/*"}"#),
      ("why", r#"{"target":"web"}"#),
      ("screen", r#"{"target":{"id":3}}"#),
      (
        "attach",
        r#"{"height":24,"target":"@dekit/console","width":80}"#,
      ),
      (
        "attach",
        r#"{"height":24,"target":"web/dev","until_exit":true,"width":80}"#,
      ),
      // `atch2`: the terminal's capabilities and cell size.
      (
        "attach",
        r#"{"caps":{"colors":"true-color","cursor_reset":0,"features":["italic","strikethrough","underline-styles","underline-colors","hyperlinks","sync","focus"],"kitty":{"graphics":["placeholders","animation"],"keyboard":31},"widths":{"flags_wide":true,"vs16_wide":true,"zwj_joins":true}},"cell_height":20,"cell_width":10,"height":24,"target":"web/dev","width":80}"#,
      ),
      ("upgrade", r#"{"binary":"/opt/dekit/bin/dekit"}"#),
      ("command", r#"{"command":"up"}"#),
      ("wait", r#"{"target":"**","timeout_ms":0}"#),
      ("wait", r#"{"for":"exit","target":"+ci"}"#),
      (
        "wait",
        r#"{"command":{"command":"restart","target":"api"},"timeout_ms":90000}"#,
      ),
      ("logs", r#"{"lines":100}"#),
      (
        "logs",
        r#"{"follow":true,"since_ms":600000,"targets":["web/*","+db"]}"#,
      ),
      ("logs", r#"{"after_seq":42,"lines":50,"targets":["web"]}"#),
      ("defaults", r#"null"#),
      ("watch", r#"null"#),
      ("watch", r#"{"target":"web/*"}"#),
      // The choices of a plan a dry reload answered.
      (
        "reload",
        r#"{"apply":true,"plan":{"changes":[{"apply":false,"kind":"removed","path":"old"}]}}"#,
      ),
      ("tasks_diff", r#"null"#),
      ("tasks_save", r#"null"#),
      (
        "attach",
        r#"{"height":24,"name":"ide","stay":true,"target":"web/dev","width":80}"#,
      ),
      ("view_switch", r#"{"name":"ide","target":"api"}"#),
      ("view_detach", r#"{"name":"ide"}"#),
      ("views", r#"null"#),
    ];
    let samples = samples();
    assert_eq!(samples.len(), expected.len());
    for (req, (method, params)) in samples.iter().zip(expected) {
      let (m, p) = req.to_wire();
      assert_eq!(m, method);
      assert_eq!(serde_json::to_string(&p).unwrap(), params);
    }
  }

  /// Append-only: result shapes are wire API too.
  #[test]
  fn golden_results_encode_exactly() {
    let ready = RpcState {
      state: "ready".to_string(),
      exit_code: None,
      signal: None,
      reason: None,
      wanted: false,
      live: false,
    };
    let exited = RpcState {
      state: "exited".to_string(),
      exit_code: Some(1),
      signal: None,
      reason: Some("ready_timeout".to_string()),
      wanted: false,
      live: false,
    };
    let list = TaskListResult {
      tasks: vec![
        RpcTaskInfo {
          id: TaskId(3),
          path: "db".to_string(),
          label: None,
          kind: None,
          state: ready.clone(),
          spec: None,
          changes: None,
          base: None,
          origin: None,
          progress: None,
          run: 0,
          last: None,
        },
        RpcTaskInfo {
          id: TaskId(7),
          path: "web/dev".to_string(),
          label: Some("Web".to_string()),
          kind: None,
          state: exited.clone(),
          spec: None,
          changes: None,
          base: None,
          origin: None,
          progress: None,
          run: 0,
          last: None,
        },
      ],
    };
    assert_eq!(
      serde_json::to_string(&list).unwrap(),
      r#"{"tasks":[{"id":3,"path":"db","state":"ready"},{"id":7,"path":"web/dev","label":"Web","state":"exited","exit_code":1,"reason":"ready_timeout"}]}"#
    );
    let why = RpcWhy {
      id: TaskId(7),
      path: "web/dev".to_string(),
      state: RpcState {
        wanted: true,
        ..exited
      },
      supported: true,
      vetoed: false,
      pinned: false,
      saved_pin: false,
      required_by: vec!["@dekit/console".to_string()],
      deps: vec![RpcWhyDep {
        path: "db".to_string(),
        state: RpcState {
          wanted: true,
          ..ready
        },
        satisfied: true,
      }],
      attempts: 2,
    };
    assert_eq!(
      serde_json::to_string(&why).unwrap(),
      r#"{"id":7,"path":"web/dev","state":"exited","exit_code":1,"reason":"ready_timeout","wanted":true,"supported":true,"vetoed":false,"pinned":false,"required_by":["@dekit/console"],"deps":[{"path":"db","state":"ready","wanted":true,"satisfied":true}],"attempts":2}"#
    );
    assert_eq!(
      serde_json::to_string(&ActResult { matched: 2 }).unwrap(),
      r#"{"matched":2}"#
    );
    assert_eq!(
      serde_json::to_string(&QuitResult {
        stop_within_ms: 1500
      })
      .unwrap(),
      r#"{"stop_within_ms":1500}"#
    );
    assert_eq!(
      serde_json::to_string(&ScreenResult {
        screen: "ok".to_string()
      })
      .unwrap(),
      r#"{"screen":"ok"}"#
    );
    assert_eq!(ok_result().to_string(), "{}");

    let api = RpcTaskInfo {
      id: TaskId(4),
      path: "api".to_string(),
      label: None,
      kind: Some("service".to_string()),
      state: RpcState {
        state: "idle".to_string(),
        exit_code: None,
        signal: None,
        reason: None,
        wanted: false,
        live: false,
      },
      spec: None,
      changes: None,
      base: None,
      origin: None,
      progress: None,
      run: 0,
      last: None,
    };
    let pending = RpcWaitTask {
      info: api.clone(),
      wait: WaitMark::Pending,
      blocked_by: None,
      removed: false,
      why: None,
    };
    assert_eq!(
      serde_json::to_string(&WaitTasksEvent {
        tasks: vec![pending]
      })
      .unwrap(),
      r#"{"tasks":[{"id":4,"path":"api","kind":"service","state":"idle","wait":"pending"}]}"#
    );
    // `task-removed` carries the task as it last was, marked removed.
    let removed = RpcWaitTask {
      info: api.clone(),
      wait: WaitMark::Met,
      blocked_by: None,
      removed: true,
      why: None,
    };
    assert_eq!(
      serde_json::to_string(&removed).unwrap(),
      r#"{"id":4,"path":"api","kind":"service","state":"idle","wait":"met","removed":true}"#
    );
    let failed = RpcWaitTask {
      info: api,
      wait: WaitMark::Failed,
      blocked_by: Some("db".to_string()),
      removed: false,
      why: None,
    };
    assert_eq!(
      serde_json::to_string(&WaitDoneEvent {
        wait: WaitOutcome::Failed,
        tasks: vec![failed],
        quitting: false,
      })
      .unwrap(),
      r#"{"wait":"failed","tasks":[{"id":4,"path":"api","kind":"service","state":"idle","wait":"failed","blocked_by":"db"}]}"#
    );
    assert_eq!(
      serde_json::to_string(&WaitDoneEvent {
        wait: WaitOutcome::Failed,
        tasks: Vec::new(),
        quitting: true,
      })
      .unwrap(),
      r#"{"wait":"failed","tasks":[],"quitting":true}"#
    );
    let stopped = RpcState {
      state: "idle".to_string(),
      exit_code: None,
      signal: None,
      reason: Some("kill_timeout".to_string()),
      wanted: false,
      live: false,
    };
    assert_eq!(
      serde_json::to_string(&stopped).unwrap(),
      r#"{"state":"idle","reason":"kill_timeout"}"#
    );

    let record = |seq, kind| RpcLogRecord {
      seq,
      time_ms: seq.map(|seq| 1_794_000_000_000 + seq),
      task: "web".to_string(),
      kind,
    };
    let logs = LogsResult {
      tasks: vec!["web".to_string()],
      records: vec![
        record(Some(1), RpcLogKind::Started),
        record(
          Some(2),
          RpcLogKind::Line {
            text: "listening".to_string(),
          },
        ),
        record(
          Some(3),
          RpcLogKind::Exited {
            code: Some(1),
            signal: None,
          },
        ),
        record(None, RpcLogKind::Dropped { count: 120 }),
        record(
          None,
          RpcLogKind::Open {
            text: "50%".to_string(),
          },
        ),
      ],
      more: false,
    };
    let json = serde_json::to_string(&logs).unwrap();
    assert_eq!(
      json,
      concat!(
        r#"{"tasks":["web"],"records":["#,
        r#"{"seq":1,"time_ms":1794000000001,"task":"web","kind":"started"},"#,
        r#"{"seq":2,"time_ms":1794000000002,"task":"web","kind":"line","text":"listening"},"#,
        r#"{"seq":3,"time_ms":1794000000003,"task":"web","kind":"exited","code":1},"#,
        r#"{"task":"web","kind":"dropped","count":120},"#,
        r#"{"task":"web","kind":"open","text":"50%"}"#,
        r#"]}"#,
      )
    );
    assert_eq!(serde_json::from_str::<LogsResult>(&json).unwrap(), logs);

    let bell = TaskBellEvent { id: TaskId(7) };
    let json = serde_json::to_string(&bell).unwrap();
    assert_eq!(json, r#"{"id":7}"#);
    assert_eq!(serde_json::from_str::<TaskBellEvent>(&json).unwrap(), bell);

    let notify = TaskNotifyEvent {
      id: TaskId(7),
      notify: crate::protocol::ctl::NotifyEvent {
        title: "Build".to_string(),
        body: "done".to_string(),
        urgency: crate::protocol::ctl::NotifyUrgency::Normal,
      },
    };
    let json = serde_json::to_string(&notify).unwrap();
    assert_eq!(json, r#"{"id":7,"title":"Build","body":"done"}"#);
    assert_eq!(
      serde_json::from_str::<TaskNotifyEvent>(&json).unwrap(),
      notify
    );

    let critical = TaskNotifyEvent {
      id: TaskId(9),
      notify: crate::protocol::ctl::NotifyEvent {
        title: String::new(),
        body: "failed".to_string(),
        urgency: crate::protocol::ctl::NotifyUrgency::Critical,
      },
    };
    let json = serde_json::to_string(&critical).unwrap();
    assert_eq!(json, r#"{"id":9,"body":"failed","urgency":"critical"}"#);
    assert_eq!(
      serde_json::from_str::<TaskNotifyEvent>(&json).unwrap(),
      critical
    );

    let progress = TaskProgressEvent {
      id: TaskId(7),
      progress: Some(RpcProgress {
        state: RpcProgressState::Normal,
        value: Some(65),
      }),
    };
    let json = serde_json::to_string(&progress).unwrap();
    assert_eq!(json, r#"{"id":7,"state":"normal","value":65}"#);
    assert_eq!(
      serde_json::from_str::<TaskProgressEvent>(&json).unwrap(),
      progress
    );

    let indet = TaskProgressEvent {
      id: TaskId(7),
      progress: Some(RpcProgress {
        state: RpcProgressState::Indeterminate,
        value: None,
      }),
    };
    let json = serde_json::to_string(&indet).unwrap();
    assert_eq!(json, r#"{"id":7,"state":"indeterminate"}"#);
    assert_eq!(
      serde_json::from_str::<TaskProgressEvent>(&json).unwrap(),
      indet
    );

    let cleared = TaskProgressEvent {
      id: TaskId(7),
      progress: None,
    };
    let json = serde_json::to_string(&cleared).unwrap();
    assert_eq!(json, r#"{"id":7}"#);
    assert_eq!(
      serde_json::from_str::<TaskProgressEvent>(&json).unwrap(),
      cleared
    );
  }

  #[test]
  fn every_request_round_trips_through_wire() {
    for req in samples() {
      let (method, params) = req.to_wire();
      let back = RpcRequest::from_wire(&method, params)
        .unwrap_or_else(|e| panic!("{method}: {e}"));
      assert_eq!(back, req);
    }
  }

  /// What an older console adds a copy with is refused, not laid over
  /// `defaults`.
  #[test]
  fn an_add_without_defaults_is_refused() {
    let add = |defaults| {
      let params = json!({
        "command": "add", "target": "api", "spec": {"cmd": ["api"]},
        "defaults": defaults,
      });
      RpcRequest::from_wire("command", params)
    };
    assert_eq!(add(false).unwrap_err().code, codes::INVALID_PARAMS);
    assert!(add(true).is_ok());
  }

  #[test]
  fn methods_list_matches_the_enum() {
    let from_samples: std::collections::HashSet<String> =
      samples().iter().map(|req| req.to_wire().0).collect();
    let listed: std::collections::HashSet<String> =
      METHODS.iter().map(|m| m.to_string()).collect();
    assert_eq!(from_samples, listed);
  }

  #[test]
  fn unknown_method_is_reported_as_such() {
    let err = RpcRequest::from_wire("frobnicate", Value::Null).unwrap_err();
    assert_eq!(err.code, codes::UNKNOWN_METHOD);
  }

  #[test]
  fn bad_params_are_reported_as_such() {
    let err = RpcRequest::from_wire("why", serde_json::json!({"target": 5}))
      .unwrap_err();
    assert_eq!(err.code, codes::INVALID_PARAMS);
    let err = RpcRequest::from_wire(
      "command",
      serde_json::json!({"command": "start", "target": "*::x"}),
    )
    .unwrap_err();
    assert_eq!(err.code, codes::INVALID_PARAMS);
  }

  #[test]
  fn missing_params_object_is_tolerated() {
    assert_eq!(
      RpcRequest::from_wire("ls", Value::Null).unwrap(),
      RpcRequest::Ls { target: None }
    );
  }

  #[test]
  fn unknown_param_fields_are_ignored() {
    let req = RpcRequest::from_wire(
      "why",
      serde_json::json!({"target": "x", "future_field": true}),
    )
    .unwrap();
    assert_eq!(
      req,
      RpcRequest::Why {
        target: Target::glob("x")
      }
    );
  }
}
