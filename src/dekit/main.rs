use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::anyhow;
use clap::{Arg, Command as ClapCommand};
use rquickjs::CatchResultExt;
use tokio::time::{Instant, sleep};

use crate::{
  attach_client::{AttachArgs, AttachEnd, client_main, no_views},
  command::Command,
  config::task::is_script,
  console::{
    app::{self as console, Setup},
    host::{Ended, run_on_terminal},
    link::{Link, socket_connector},
  },
  dekit::{
    completions::{self, Shell},
    logs_client::{LogsArgs, cli_logs},
    output::{
      Cell, CliError, ColorMode, KvList, Output, StreamStyle, Table,
      did_you_mean_hint, suggest_closest,
    },
    rpc_client::{RpcConn, rpc_request},
    server::run_server,
    wait_client::{cli_wait, timeout_ms},
  },
  js::js_vm::JsVm,
  kernel::{
    kernel::{KILL_WAIT, SAVE_TIMEOUT},
    task::STOP_TIMEOUT,
  },
  protocol::{
    ActResult, RpcRequest, RpcState, RpcWhy, ScreenResult, TaskListResult,
    WaitFor,
    ctl::{RpcError, codes},
    rpc::{UpgradeResult, ViewsResult},
  },
  reload::{ChangeKind, ReloadResult},
  runner::{
    RunnerKind, RunnerSpec, clear_default_binary, lockfile,
    read_default_binary, resolve_kernel_binary, set_default_binary,
    socket::connect_client_socket,
  },
  spec::{HIDDEN_VALUE, hide_env},
  target::{Runner, Selector, Target, parse_runner},
  tasks_diff::TasksDiff,
  tasks_dump::TasksDump,
};

/// Render a wire state (token + optional exit detail) for humans.
pub(crate) fn human_state(s: &RpcState) -> String {
  match s.reason.as_deref() {
    Some("ready_timeout") => return format!("{} (not ready in time)", s.state),
    Some("kill_timeout") => return format!("{} (stop timed out)", s.state),
    _ => (),
  }
  match (s.state.as_str(), s.wanted, s.live) {
    ("idle", true, true) => return "idle (waiting on deps)".to_string(),
    ("idle", true, false) => return "idle (blocked by deps)".to_string(),
    _ => (),
  }
  match (s.exit_code, s.signal) {
    (Some(code), _) => format!("{} (code {})", s.state, code),
    (_, Some(signal)) => format!("{} (signal {})", s.state, signal),
    (None, None) => s.state.clone(),
  }
}

/// `human_state` without the note on what an idle task waits on, for a
/// line that names the dep itself.
pub(crate) fn human_state_bare(s: &RpcState) -> String {
  human_state(&RpcState {
    wanted: false,
    live: false,
    ..s.clone()
  })
}

/// Report a selector verb result.
/// `nouns` name one of what the verb acts on, and several.
fn print_acted(
  result: serde_json::Value,
  out: &Output,
  verb: &str,
  nouns: (&str, &str),
  zero: &str,
) -> anyhow::Result<usize> {
  if out.json {
    out.emit_json(&result)?;
    let acted: ActResult = serde_json::from_value(result)?;
    return Ok(acted.matched);
  }
  let acted: ActResult = serde_json::from_value(result)?;
  match acted.matched {
    0 => out.writeln_stdout(&out.stdout.dim(zero))?,
    1 => out.writeln_stdout(&format!(
      "{} 1 {}.",
      out.stdout.green(verb),
      nouns.0
    ))?,
    n => out.writeln_stdout(&format!(
      "{} {n} {}.",
      out.stdout.green(verb),
      nouns.1
    ))?,
  }
  Ok(acted.matched)
}

const TASKS: (&str, &str) = ("task", "tasks");

/// Formats the task list as aligned columns, coloring states when enabled.
fn format_task_list(
  tasks: &[crate::protocol::RpcTaskInfo],
  style: &StreamStyle,
) -> String {
  let mut table = Table::new();
  for t in tasks {
    let state_plain = human_state(&t.state);
    let state_styled = style.task_state(&t.state, &state_plain);
    let mut row = vec![
      Cell::plain(&t.path),
      Cell::styled(state_plain, state_styled),
    ];
    if let Some(p) = &t.progress {
      let pct = format!("{}%", p.value.unwrap_or(0).min(100));
      row.push(Cell::styled(&pct, style.cyan(&pct)));
    }
    table.row(row);
  }
  table.render()
}

fn print_task_list(
  result: serde_json::Value,
  out: &Output,
) -> anyhow::Result<()> {
  let list: TaskListResult = serde_json::from_value(result)?;
  if out.json {
    out.emit_json(&list)?;
  } else if list.tasks.is_empty() {
    out.writeln_stdout(&out.stdout.dim("No tasks."))?;
  } else {
    out.writeln_stdout(&format_task_list(&list.tasks, &out.stdout))?;
  }
  Ok(())
}

fn print_why(result: serde_json::Value, out: &Output) -> anyhow::Result<()> {
  let why: RpcWhy = serde_json::from_value(result)?;
  if out.json {
    out.emit_json(&why)?;
    return Ok(());
  }
  let style = &out.stdout;
  let state_plain = human_state(&why.state);
  let state_styled = style.task_state(&why.state, &state_plain);
  out.writeln_stdout(&format!(
    "{}: {}",
    style.bold(&why.path),
    state_styled
  ))?;

  let mut kv = KvList::new().indent(2);
  kv.push("wanted", why.state.wanted.to_string());
  // Wanted and not supported: a dep holds it back, as an ended run is
  // supported. Not live, the dep won't get ready by itself.
  if why.state.wanted && !why.supported {
    if why.state.live {
      kv.push("waiting", style.yellow("a dependency is not ready yet"));
    } else {
      kv.push(
        "blocked",
        style.red("a dependency won't get ready by itself"),
      );
    }
  }
  if why.vetoed {
    kv.push("vetoed", style.red("yes (start it to clear)"));
  }
  kv.push("pinned", why.pinned.to_string());
  if !why.required_by.is_empty() {
    kv.push("required by", why.required_by.join(", "));
  }
  if why.attempts > 0 {
    kv.push("restart attempts", style.yellow(&why.attempts.to_string()));
  }
  out.writeln_stdout(&kv.render(style))?;

  if why.saved_pin {
    out.writeln_stdout(&format!(
      "  {}",
      style.dim("started at the last `dekit down`; `dekit up` starts it again")
    ))?;
  }
  if !why.deps.is_empty() {
    out.writeln_stdout(&format!("  {}", style.dim("deps:")))?;
    let mut table = Table::new().indent(4);
    for dep in &why.deps {
      let mut notes = Vec::new();
      if !dep.state.wanted {
        notes.push("not wanted");
      }
      if !dep.satisfied {
        notes.push("not satisfied");
      }
      let dep_state_plain = human_state(&dep.state);
      let dep_state_styled = style.task_state(&dep.state, &dep_state_plain);
      let mut row = vec![
        Cell::plain(&dep.path),
        Cell::styled(dep_state_plain, dep_state_styled),
      ];
      if !notes.is_empty() {
        let note = format!("({})", notes.join(", "));
        row.push(Cell::styled(&note, style.dim(&note)));
      }
      table.row(row);
    }
    out.writeln_stdout(&table.render())?;
  }
  Ok(())
}

/// Close task paths or `+tags` for a target that matched nothing, written
/// as the user would type them: with the target's runner and space, so a
/// suggestion acts where the typed target would have. Asks a running
/// runner, with a tight timeout; never starts one.
async fn target_suggestions(
  runner: &RunnerSpec,
  typed: &Target,
) -> Vec<String> {
  let Target::Select {
    runner: qualifier,
    space,
    selector,
  } = typed
  else {
    return Vec::new();
  };
  if let Selector::Glob(pat) = selector
    && pat.contains(['*', '?', '['])
  {
    return Vec::new();
  }
  let in_place = |selector: Selector| Target::Select {
    runner: qualifier.clone(),
    space: space.clone(),
    selector,
  };

  // Only the tasks in the target's space are what it could have meant.
  let all = in_place(Selector::Glob("**".to_string())).without_runner();
  let fut = rpc_request(runner, RpcRequest::Ls { target: Some(all) }, false);
  let Ok(Ok(value)) =
    tokio::time::timeout(Duration::from_millis(200), fut).await
  else {
    return Vec::new();
  };
  let Ok(list) = serde_json::from_value::<TaskListResult>(value) else {
    return Vec::new();
  };

  let closest = |needle: &str, known: Vec<String>| -> Vec<String> {
    let refs: Vec<&str> = known.iter().map(String::as_str).collect();
    suggest_closest(needle, refs, 3)
      .into_iter()
      .map(String::from)
      .collect()
  };
  let found: Vec<Selector> = match selector {
    Selector::Tag(tag) => {
      let tags = completions::collect_tags(&list).into_iter().collect();
      closest(tag, tags).into_iter().map(Selector::Tag).collect()
    }
    Selector::Glob(path) => {
      let paths = list
        .tasks
        .into_iter()
        .filter_map(|t| t.path.parse::<Target>().ok()?.key().ok())
        .map(|key| key.path.to_string())
        .collect();
      closest(path, paths)
        .into_iter()
        .map(Selector::Glob)
        .collect()
    }
  };
  found
    .into_iter()
    .map(|selector| in_place(selector).to_string())
    .collect()
}

/// Enriches a `no_match` RPC error with a `did you mean` hint when close
/// task paths or tags exist on the runner. `typed` is the target as the
/// user wrote it, runner qualifier included.
async fn enrich_target_error(
  runner: &RunnerSpec,
  typed: &Target,
  err: anyhow::Error,
) -> anyhow::Error {
  let is_no_match = err
    .downcast_ref::<RpcError>()
    .is_some_and(|e| e.code == codes::NO_MATCH);
  if !is_no_match {
    return err;
  }
  let suggestions = target_suggestions(runner, typed).await;
  let refs: Vec<&str> = suggestions.iter().map(String::as_str).collect();
  if let Some(hint) = did_you_mean_hint(&refs) {
    let code = err
      .downcast_ref::<RpcError>()
      .map(|e| e.code.clone())
      .unwrap_or_else(|| codes::NO_MATCH.to_string());
    return CliError::new(format!("{err:#}"))
      .with_code(code)
      .with_hint(hint)
      .into();
  }
  err
}

/// `--chdir` explicitly selects a project root. Processes spawned by a
/// runner (script tasks) inherit their runner's identity through
/// `DEKIT_RUNNER_ROOT`/`DEKIT_RUNNER_KIND`. Otherwise use the nearest
/// project; outside a project the host runner must be named explicitly.
fn resolve_runner(matches: &clap::ArgMatches) -> anyhow::Result<RunnerSpec> {
  if let Some(dir) = matches.get_one::<String>("chdir") {
    return RunnerSpec::project(Path::new(dir));
  }
  if let Some(root) = std::env::var_os(crate::runner::ENV_RUNNER_ROOT) {
    let kind = match std::env::var(crate::runner::ENV_RUNNER_KIND) {
      Ok(kind) => RunnerKind::from_name(&kind).ok_or_else(|| {
        anyhow!("bad {} '{kind}'", crate::runner::ENV_RUNNER_KIND)
      })?,
      Err(_) => RunnerKind::Project,
    };
    return RunnerSpec::exact(kind, Path::new(&root));
  }
  RunnerSpec::discover(&std::env::current_dir()?)
}

/// Stops the runner with `down` or `quit`. Returns false when it was not
/// running.
async fn shutdown_runner(
  runner: &RunnerSpec,
  command: Command,
) -> anyhow::Result<bool> {
  let paths = lockfile::runner_paths(runner)?;
  let mut was_running = false;
  // Keep one request alive across polls. Leaving this loop cancels it,
  // including any connection attempts still waiting for a hello.
  let mut target = None;
  let mut quit_error = None;
  let mut request = None;

  // A graceful quit gets as long as the runner says its stops can take;
  // a runner that can't be asked gets what a runner with default
  // settings says for one task. Then it is
  // force-killed by pid and gets a few more seconds to release its lock
  // as it dies.
  let started = Instant::now();
  let margin = Duration::from_secs(5);
  let mut quit_deadline =
    started + SAVE_TIMEOUT + STOP_TIMEOUT + KILL_WAIT + margin;
  let mut killed = None;
  loop {
    match lockfile::runner_state(runner, &paths)? {
      lockfile::RunnerState::Absent => return Ok(was_running),
      lockfile::RunnerState::Stale(_) | lockfile::RunnerState::Failed(_) => {
        lockfile::cleanup_paths(&paths)?;
        return Ok(was_running);
      }
      lockfile::RunnerState::Ready(record) => {
        if target.as_ref().is_some_and(|owner| owner != &record.owner) {
          return Ok(true);
        }
        if killed.is_none() && Instant::now() >= quit_deadline {
          force_kill_runner(&record.owner, quit_deadline - started)?;
          killed = Some(record.owner.pid);
        } else if target.is_none() && killed.is_none() {
          target = Some(record.owner.clone());
          request = Some(Box::pin(request_runner_quit(
            runner,
            record.owner,
            command.clone(),
          )));
        }
      }
      // A runner still Starting past the grace is wedged in bootstrap
      // (a hung on_init hook, say): it never bound a socket, so Quit
      // has nowhere to go — kill it by the identity it wrote to its
      // lock the instant it started.
      lockfile::RunnerState::Starting => {
        if killed.is_none() && Instant::now() >= quit_deadline {
          match lockfile::runner_owner(runner) {
            Some(owner) if target.as_ref().is_some_and(|t| t != &owner) => {
              return Ok(true);
            }
            Some(owner) => {
              force_kill_runner(&owner, quit_deadline - started)?;
              killed = Some(owner.pid);
            }
            None => anyhow::bail!(
              "runner is wedged starting up but wrote no identity to kill"
            ),
          }
        }
      }
    }
    was_running = true;
    if Instant::now() >= quit_deadline + margin {
      break;
    }
    let poll = sleep(Duration::from_millis(100));
    if killed.is_none()
      && let Some(req) = &mut request
    {
      let result = tokio::select! {
        result = req => result,
        _ = poll => continue,
      };
      request = None;
      match result {
        Ok(within) => quit_deadline = Instant::now() + within + margin,
        Err(err) => quit_error = Some(err),
      }
    } else {
      poll.await;
    }
  }

  let message = match killed {
    Some(pid) => {
      format!("killed the runner (pid {pid}), but its lock is still held")
    }
    None => format!(
      "runner did not stop within {}s and published no pid to kill",
      (quit_deadline - started).as_secs()
    ),
  };
  match quit_error {
    Some(quit_error) => Err(quit_error.context(message)),
    None => Err(anyhow!(message)),
  }
}

/// Force-kill a runner by verified identity and reap its task session.
fn force_kill_runner(
  owner: &lockfile::OwnerInfo,
  waited: Duration,
) -> anyhow::Result<()> {
  let lockfile::OwnerInfo {
    pid,
    start_time,
    sid,
  } = *owner;
  if crate::runner::kill::kill_verified(pid, start_time)? {
    eprintln!(
      "Runner did not stop within {}s; killed pid {pid}.",
      waited.as_secs()
    );
    // The spawned runner owns its session and every task inherits it;
    // reap them so the kill leaves no orphans. A foreground runner
    // (sid != pid) shares the user's session, never swept.
    #[cfg(unix)]
    if sid == pid {
      match crate::runner::kill::kill_session(sid) {
        Ok(0) => {}
        Ok(left) => eprintln!("{left} task process(es) survived the reap."),
        Err(err) => eprintln!("Failed to reap the runner's tasks: {err:#}"),
      }
    }
    #[cfg(not(unix))]
    let _ = sid;
  }
  Ok(())
}

/// Sends `down` or `quit`; the runner's answer is how long its stops can
/// take.
async fn request_runner_quit(
  runner: &RunnerSpec,
  owner: lockfile::OwnerInfo,
  command: Command,
) -> anyhow::Result<Duration> {
  // Retry only the connection and handshake. A lost reply can mean
  // quit is already in progress, and a second quit skips task stops.
  let mut conn = loop {
    match RpcConn::connect(runner, false).await {
      Ok(conn) => {
        // A replacement can bind the same socket before we connect.
        // Check the owner after hello, while holding the connection.
        if let lockfile::RunnerState::Ready(r) =
          lockfile::get_runner_state(runner)?
          && r.owner == owner
        {
          break conn;
        }
      }
      Err(err) => log::debug!("Cannot connect for shutdown: {err:#}"),
    }
    sleep(Duration::from_millis(200)).await;
  };
  let reply = conn.request(RpcRequest::Command(command)).await?;
  let reply = serde_json::from_value::<crate::protocol::QuitResult>(reply)?;
  Ok(Duration::from_millis(reply.stop_within_ms))
}

/// The record's own JSON, minus the file-format `schema` field: the one
/// base object every `runner list`/`runner status` rendering builds on.
fn record_json(
  record: &lockfile::RunnerRecord,
) -> serde_json::Map<String, serde_json::Value> {
  let value = serde_json::to_value(record).expect("record serializes");
  let serde_json::Value::Object(mut map) = value else {
    unreachable!("record serializes to an object")
  };
  map.remove("schema");
  map
}

fn runner_json(info: &lockfile::RunnerInfo) -> serde_json::Value {
  let mut map = record_json(&info.contents);
  map.insert("running".to_string(), info.is_running.into());
  serde_json::Value::Object(map)
}

fn running_record(
  runner: &RunnerSpec,
) -> anyhow::Result<lockfile::RunnerRecord> {
  match lockfile::get_runner_state(runner)? {
    lockfile::RunnerState::Ready(record) => Ok(record),
    lockfile::RunnerState::Absent
    | lockfile::RunnerState::Starting
    | lockfile::RunnerState::Stale(_)
    | lockfile::RunnerState::Failed(_) => {
      anyhow::bail!("Runner is not running. Start it with `dekit up`.")
    }
  }
}

/// Replaces the runner live with `binary`; the reply comes from the new
/// image. A resume that fails after the switch records why, then exits.
async fn switch_runner(
  runner: &RunnerSpec,
  binary: &Path,
) -> anyhow::Result<UpgradeResult> {
  let request = RpcRequest::Upgrade {
    binary: binary.to_string_lossy().into_owned(),
  };
  match rpc_request(runner, request, false).await {
    Ok(result) => Ok(serde_json::from_value(result)?),
    Err(err) => match lockfile::get_runner_state(runner)? {
      lockfile::RunnerState::Failed(error) => anyhow::bail!("{error}"),
      lockfile::RunnerState::Absent
      | lockfile::RunnerState::Starting
      | lockfile::RunnerState::Ready(_)
      | lockfile::RunnerState::Stale(_) => Err(err),
    },
  }
}

/// Switches every running runner that runs an older version of this
/// binary, which is what an update leaves behind. Runners on another
/// binary follow their own kernel.
async fn upgrade_all(out: &Output) -> anyhow::Result<()> {
  let exe = dunce::canonicalize(std::env::current_exe()?)?;
  let version = env!("CARGO_PKG_VERSION");
  let mut results = Vec::new();
  let mut failed = false;
  for info in lockfile::list_runners()? {
    if !info.is_running {
      continue;
    }
    let record = info.contents;
    let root = &record.root;
    let was = &record.version;
    let mut error = None;
    let (result, note) = if Path::new(&record.binary) != exe {
      (
        "kept",
        format!("Kept {root} on dekit {was} ({}).", record.binary),
      )
    } else if was == version {
      ("current", format!("{root} already runs dekit {version}."))
    } else if cfg!(windows) {
      (
        "restart_needed",
        format!(
          "{root} runs dekit {was} until its runner restarts (`dekit down`, then `dekit up`)."
        ),
      )
    } else {
      let switched =
        match RunnerSpec::exact(record.kind.clone(), Path::new(root)) {
          Ok(runner) => switch_runner(&runner, &exe).await,
          Err(err) => Err(err),
        };
      match switched {
        Ok(_) => (
          "upgraded",
          format!("Upgraded {root} from dekit {was} to {version}."),
        ),
        Err(err) => {
          error = Some(format!("{err:#}"));
          ("failed", format!("Could not upgrade {root}: {err:#}"))
        }
      }
    };
    if error.is_some() {
      failed = true;
      if !out.json {
        out.error(&note);
      }
    } else if !out.json {
      let styled = match result {
        "upgraded" => out.stdout.green(&note),
        "restart_needed" => out.stdout.yellow(&note),
        _ => out.stdout.dim(&note),
      };
      out.writeln_stdout(&styled)?;
    }
    results.push(serde_json::json!({
      "kind": record.kind,
      "root": root,
      "result": result,
      "version": if result == "upgraded" { version } else { was },
      "error": error,
    }));
  }
  if out.json {
    out.emit_json(&results)?;
  } else if results.is_empty() {
    out.writeln_stdout(&out.stdout.dim("No runners are running."))?;
  }
  if failed {
    anyhow::bail!("could not upgrade every runner");
  }
  Ok(())
}

/// What to say when a runner is behind its selected kernel: another
/// binary is selected, or an update replaced this one under the runner.
fn upgrade_hint(
  record: &lockfile::RunnerRecord,
  selected: &Path,
) -> Option<String> {
  if Path::new(&record.binary) != selected {
    return Some(format!(
      "Selected kernel is {}; run `dekit runner upgrade` to switch live.",
      selected.display()
    ));
  }
  let version = env!("CARGO_PKG_VERSION");
  let this = std::env::current_exe().and_then(dunce::canonicalize);
  if record.version != version && this.is_ok_and(|exe| exe == selected) {
    return Some(format!(
      "The kernel is now dekit {version}; run `dekit runner upgrade` to switch live."
    ));
  }
  None
}

async fn start_runner(runner: &RunnerSpec, out: &Output) -> anyhow::Result<()> {
  match lockfile::get_runner_state(runner)? {
    lockfile::RunnerState::Ready(record) => {
      if out.json {
        out.emit_json(&serde_json::json!({
          "started": false,
          "already_running": true,
          "pid": record.owner.pid,
          "root": runner.root,
          "warnings": record.warnings,
        }))?;
      } else {
        out.writeln_stdout(&format!(
          "Runner already running (pid={}).",
          record.owner.pid
        ))?;
      }
      return Ok(());
    }
    lockfile::RunnerState::Absent
    | lockfile::RunnerState::Starting
    | lockfile::RunnerState::Stale(_)
    | lockfile::RunnerState::Failed(_) => {}
  };
  let connection = connect_client_socket(runner, true).await?;
  drop(connection);
  let record = match lockfile::get_runner_state(runner)? {
    lockfile::RunnerState::Ready(record) => Some(record),
    lockfile::RunnerState::Absent
    | lockfile::RunnerState::Starting
    | lockfile::RunnerState::Stale(_)
    | lockfile::RunnerState::Failed(_) => None,
  };
  if out.json {
    out.emit_json(&serde_json::json!({
      "started": true,
      "already_running": false,
      "pid": record.as_ref().map(|r| r.owner.pid),
      "root": runner.root,
      "warnings": record.as_ref().map(|r| &r.warnings).cloned().unwrap_or_default(),
    }))?;
  } else {
    out.writeln_stdout(&format!(
      "{} for {}.",
      out.stdout.green("Runner started"),
      runner.root.display()
    ))?;
    if let Some(record) = record {
      print_warnings_with(&record.warnings, out);
    }
  }
  Ok(())
}

pub fn print_warnings(warnings: &[String]) {
  let out = Output::detect_from_env();
  print_warnings_with(warnings, &out);
}

fn print_warnings_with(warnings: &[String], out: &Output) {
  for warning in warnings {
    out.warning(warning);
  }
}

/// The flag that shows what variables are set to.
fn env_arg() -> Arg {
  Arg::new("env")
    .long("env")
    .action(clap::ArgAction::SetTrue)
    .help("Show the values of env variables, which are hidden otherwise")
}

/// Hides the values of the variables in the definitions of an `ls`.
fn hide_task_env(list: &mut serde_json::Value) {
  let tasks = list.get_mut("tasks").and_then(|tasks| tasks.as_array_mut());
  for task in tasks.into_iter().flatten() {
    for layer in ["spec", "changes", "base"] {
      let env = task.get_mut(layer).and_then(|layer| layer.get_mut("env"));
      let env = env.and_then(|env| env.as_object_mut());
      for (_, value) in env.into_iter().flatten() {
        if !value.is_null() {
          *value = HIDDEN_VALUE.into();
        }
      }
    }
  }
}

/// A reload's plan, one line for each change.
fn print_reload(result: &ReloadResult, out: &Output) -> anyhow::Result<()> {
  let ReloadResult {
    plan,
    applied,
    errors,
  } = result;
  let style = &out.stdout;
  let sym = style.symbols();
  let taken = |apply: bool, failed: bool| match (failed, apply, applied) {
    (true, _, _) => ("failed", style.red("[failed]")),
    (false, true, true) => ("taken", style.green("[taken]")),
    (false, true, false) => ("to take", style.yellow("[to take]")),
    (false, false, _) => ("kept as is", style.dim("[kept as is]")),
  };
  if plan.len() == 0 {
    out.writeln_stdout(&style.dim("Nothing new in the config."))?;
  }
  for change in &plan.changes {
    let mark_plain = change.kind.mark().to_string();
    let mark = style.change_mark(&mark_plain);
    let mut line = format!("  {mark} {}", style.bold(&change.path));
    if !change.fields.is_empty() {
      let field = |field: &crate::reload::Field| match field.kept {
        true => format!("{} (yours stays)", field.key),
        false => field.key.clone(),
      };
      let keys: Vec<String> = change.fields.iter().map(field).collect();
      line.push_str(&format!("  {}", keys.join(", ")));
    }
    let note = match (&change.reason, change.kind) {
      (Some(reason), _) => Some(reason.text()),
      (None, ChangeKind::Written) => Some("now in the config".to_string()),
      (None, _) => None,
    };
    if let Some(note) = note {
      line.push_str(&format!("  {}", style.dim(&format!("({note})"))));
    }
    let (_, badge) = taken(change.apply, change.failed);
    out.writeln_stdout(&format!("{line}  {badge}"))?;
  }
  if let Some(order) = &plan.order {
    let (_, badge) = taken(order.apply, false);
    out.writeln_stdout(&format!(
      "  {} the config reordered its tasks  {badge}",
      style.change_mark(sym.reorder)
    ))?;
  }
  for error in errors {
    out.error(error);
  }
  let to_take = plan.changes.iter().any(|change| change.apply)
    || plan.order.as_ref().is_some_and(|order| order.apply);
  if !applied && to_take {
    out.writeln_stdout(
      "`dekit reload --yes` takes these; the console picks one by one.",
    )?;
  }
  Ok(())
}

/// A `Command::Add` from `spawn`/`run` arguments.
fn add_command(
  sub_m: &clap::ArgMatches,
  target: Target,
) -> anyhow::Result<Command> {
  // Relative to where the command is typed, not to the runner.
  let cwd = match sub_m.get_one::<String>("cwd") {
    Some(cwd) => std::env::current_dir()?.join(cwd),
    None => std::env::current_dir()?,
  };
  let cmd: Vec<String> =
    sub_m.get_many::<String>("cmd").unwrap().cloned().collect();
  let deps = sub_m
    .get_many::<String>("dep")
    .into_iter()
    .flatten()
    .map(|dep| {
      let dep = dep.parse::<Target>()?;
      if dep.runner().is_some() {
        anyhow::bail!("dep '{}': deps live in the task's own runner", dep);
      }
      Ok(dep)
    })
    .collect::<anyhow::Result<Vec<_>>>()?;
  let tags: Vec<String> = sub_m
    .get_many::<String>("tag")
    .map(|v| v.cloned().collect())
    .unwrap_or_default();
  let mut env = serde_yaml::Mapping::new();
  if let Some(vals) = sub_m.get_many::<String>("env") {
    for val in vals {
      let (k, v) = val
        .split_once('=')
        .ok_or_else(|| anyhow!("--env expects KEY=VALUE, got `{}`", val))?;
      env.insert(k.into(), v.into());
    }
  }
  let mut spec = crate::spec::TaskEntryYaml::with_cmd(cmd);
  spec.set_strings("deps", deps.iter().map(Target::to_string).collect());
  spec.set_strings("tags", tags);
  spec.set("cwd", Some(cwd.to_string_lossy().into_owned().into()));
  if !env.is_empty() {
    spec.set("env", Some(serde_yaml::Value::Mapping(env)));
  }
  Ok(Command::Add {
    target,
    spec,
    place: Default::default(),
    start: true,
  })
}

/// The exit code a foreground `run` should end with, from the final
/// state the runner reported in the `task_exited` bye.
fn run_exit_code(state: Option<&RpcState>) -> i32 {
  let Some(state) = state else {
    return 1;
  };
  if state.reason.is_some() {
    return 1;
  }
  if let Some(code) = state.exit_code {
    return code;
  }
  if let Some(signal) = state.signal {
    return 128 + signal;
  }
  if state.state == "done" { 0 } else { 1 }
}

/// Attaches the terminal to a task's screen on `runner`.
async fn attach(
  runner: RunnerSpec,
  args: AttachArgs,
  start: bool,
) -> anyhow::Result<()> {
  let (sender, receiver) = connect_client_socket(&runner, start).await?;
  client_main(args, sender, receiver).await?;
  Ok(())
}

/// `dekit view`: what acts on views, the named attach sessions.
async fn view_verb(
  matches: &clap::ArgMatches,
  verb: &str,
  sub_m: &clap::ArgMatches,
  out: &Output,
) -> anyhow::Result<()> {
  let name = || {
    sub_m
      .get_one::<String>("name")
      .cloned()
      .expect("clap requires name")
  };
  let older = |err: anyhow::Error| match err.downcast_ref::<RpcError>() {
    Some(rpc) if rpc.code == codes::UNKNOWN_METHOD => no_views().into(),
    _ => err,
  };
  match verb {
    "switch" => {
      let typed = arg_target(sub_m)?.expect("clap requires target");
      let (runner, target) = resolve_target(matches, typed.clone())?;
      let view = name();
      let request = RpcRequest::ViewSwitch {
        name: view.clone(),
        target,
      };
      let result = rpc_request(&runner, request, false).await.map_err(older)?;
      if out.json {
        return out.emit_json(&result);
      }
      out.writeln_stdout(&format!(
        "{} {} to {}.",
        out.stdout.green("Switched"),
        out.stdout.bold(&view),
        out.stdout.bold(&typed.to_string())
      ))
    }
    "detach" => {
      let runner = arg_runner(matches, sub_m)?;
      let view = name();
      let request = RpcRequest::ViewDetach { name: view.clone() };
      let result = rpc_request(&runner, request, false).await.map_err(older)?;
      if out.json {
        return out.emit_json(&result);
      }
      out.writeln_stdout(&format!(
        "{} {}.",
        out.stdout.green("Detached"),
        out.stdout.bold(&view)
      ))
    }
    "list" => {
      let runner = arg_runner(matches, sub_m)?;
      let result = rpc_request(&runner, RpcRequest::Views {}, false)
        .await
        .map_err(older)?;
      if out.json {
        return out.emit_json(&result);
      }
      let listed: ViewsResult = serde_json::from_value(result)?;
      if listed.views.is_empty() {
        return out.writeln_stdout(&out.stdout.dim("No views."));
      }
      let style = &out.stdout;
      let mut table = Table::new();
      for view in &listed.views {
        let task = match &view.task {
          Some(task) => Cell::plain(&task.path),
          None => Cell::styled("(removed)", style.dim("(removed)")),
        };
        table.row(vec![Cell::styled(&view.name, style.bold(&view.name)), task]);
      }
      out.writeln_stdout(&table.render())
    }
    // "view" reads as a verb too: `dekit view web`.
    other => {
      let close = suggest_closest(other, ["switch", "list", "detach"], 1);
      let hint = did_you_mean_hint(&close)
        .unwrap_or_else(|| format!("`dekit attach {other}` shows a task here"));
      let err = CliError::new(format!("unknown command `view {other}`"));
      Err(err.with_exit_code(2).with_hint(hint).into())
    }
  }
}

/// Runs the console here, on `runner`.
async fn console(runner: RunnerSpec, start: bool) -> anyhow::Result<()> {
  let (sender, receiver) = connect_client_socket(&runner, start).await?;
  let connector = socket_connector(runner.clone());
  let link =
    Link::open_with(Some(runner), connector, (sender, receiver)).await?;
  let config = std::sync::Arc::new(crate::config::config::Config::user());
  let ended = run_on_terminal(|geometry, caps| {
    console::start(Setup {
      keymap: config.keymap.build(),
      config,
      geometry,
      caps,
      links: vec![link],
      follow_user_config: true,
    })
  })
  .await?;
  if let Ended::Closed(why) = ended {
    eprintln!("dekit: {why}");
  }
  Ok(())
}

/// Carries out `command` and waits on what it acted on, for what its
/// verb implies.
async fn wait_after(
  runner: &RunnerSpec,
  command: Command,
  timeout: Option<&String>,
  out: &Output,
) -> anyhow::Result<i32> {
  let start_runner = command.starts_runner();
  let request = RpcRequest::Wait {
    target: None,
    command: Some(command),
    wait_for: None,
    timeout_ms: timeout_ms(timeout.map(String::as_str))?,
  };
  cli_wait(runner, request, start_runner, out).await
}

/// Ends the process with a wait's status; 0 returns to finish normally.
fn exit_with(code: i32) {
  if code != 0 {
    use std::io::Write as _;
    let _ = std::io::stdout().flush();
    std::process::exit(code);
  }
}

fn arg_target(sub_m: &clap::ArgMatches) -> anyhow::Result<Option<Target>> {
  sub_m
    .get_one::<String>("target")
    .map(|target| target.parse::<Target>().map_err(Into::into))
    .transpose()
}

/// Resolves a target's runner to the working dir to talk to, and returns
/// the target as the runner sees it.
fn resolve_target(
  matches: &clap::ArgMatches,
  target: Target,
) -> anyhow::Result<(RunnerSpec, Target)> {
  let chdir = matches.get_one::<String>("chdir");
  let runner = match (target.runner(), chdir) {
    (Some(_), Some(_)) => {
      anyhow::bail!("use either --chdir or a runner qualifier, not both")
    }
    (None, _) => resolve_runner(matches)?,
    (Some(runner), None) => runner_from_ref(runner)?,
  };
  Ok((runner, target.without_runner()))
}

/// The `target` args, as typed.
fn arg_targets(sub_m: &clap::ArgMatches) -> anyhow::Result<Vec<Target>> {
  let args = sub_m.get_many::<String>("target").into_iter().flatten();
  args
    .map(|arg| arg.parse::<Target>().map_err(Into::into))
    .collect()
}

/// `resolve_target` for each target, which must all be on one runner;
/// none is the discovered runner.
fn resolve_targets(
  matches: &clap::ArgMatches,
  typed: Vec<Target>,
) -> anyhow::Result<(RunnerSpec, Vec<Target>)> {
  let mut runner = None;
  let mut targets = Vec::new();
  for typed in typed {
    let (on, target) = resolve_target(matches, typed)?;
    match &runner {
      Some(first) if *first != on => {
        anyhow::bail!("the targets are on different runners")
      }
      _ => runner = Some(on),
    }
    targets.push(target);
  }
  let runner = match runner {
    Some(runner) => runner,
    None => resolve_runner(matches)?,
  };
  Ok((runner, targets))
}

pub(super) fn runner_from_ref(runner: &Runner) -> anyhow::Result<RunnerSpec> {
  match runner {
    Runner::Name(name) => match RunnerKind::from_name(name) {
      Some(RunnerKind::Project) => {
        match crate::runner::find_project_root(&std::env::current_dir()?) {
          Some(dir) => RunnerSpec::project(&dir),
          None => anyhow::bail!(
            "no project found above the current dir (looked for dekit.yaml, a git repo, or package.json)"
          ),
        }
      }
      Some(RunnerKind::Host) => RunnerSpec::host(),
      None => anyhow::bail!("unknown runner '{}'", name),
    },
    Runner::Path(path) => {
      let home = crate::runner::home_dir();
      let Some(path) = crate::runner::projects::untilde(path, home.as_deref())
      else {
        anyhow::bail!("HOME (or USERPROFILE) is not set");
      };
      RunnerSpec::project(&path)
    }
    Runner::Url(url) => {
      anyhow::bail!("remote runners are not available yet: {}", url)
    }
  }
}

/// `dekit project`: the user config's `projects:` list.
fn project_command(
  sub_m: &clap::ArgMatches,
  out: &Output,
) -> anyhow::Result<()> {
  let Some(("list", _)) = sub_m.subcommand() else {
    unreachable!("clap enforces a project subcommand");
  };
  let listed = crate::runner::projects::read()?;
  let running: Vec<PathBuf> = lockfile::list_runners()?
    .into_iter()
    .filter(|info| info.is_running && info.contents.kind == RunnerKind::Project)
    .map(|info| PathBuf::from(info.contents.root))
    .collect();
  if out.json {
    let list: Vec<_> = listed
      .projects
      .iter()
      .map(|project| {
        serde_json::json!({
          "name": project.name,
          "root": project.root,
          "running": running.contains(&project.root),
          "from": project.from,
        })
      })
      .collect();
    return out.emit_json(
      &serde_json::json!({ "projects": list, "warnings": listed.warnings }),
    );
  }
  if listed.projects.is_empty() {
    out.writeln_stdout(&out.stdout.dim(
      "No projects are listed. Add roots, or '~/dev/*' for every dir in ~/dev, to `projects:` in the user config.",
    ))?;
  } else {
    let style = &out.stdout;
    let mut table = Table::new();
    for project in &listed.projects {
      let state = if running.contains(&project.root) {
        "running"
      } else {
        "stopped"
      };
      let mut row = vec![
        Cell::styled(&project.name, style.bold(&project.name)),
        Cell::styled(state, style.runner_state(state)),
        Cell::plain(listed.tilde(&project.root)),
      ];
      if let Some(from) = &project.from {
        let note = format!("(from {from})");
        row.push(Cell::styled(&note, style.dim(&note)));
      }
      table.row(row);
    }
    out.writeln_stdout(&table.render())?;
  }
  print_warnings_with(&listed.warnings, out);
  Ok(())
}

/// Runner selection for `dekit runner` subcommands: an explicit runner
/// reference (`host`, `project`, a path), else the discovered runner.
fn arg_runner(
  matches: &clap::ArgMatches,
  sub_m: &clap::ArgMatches,
) -> anyhow::Result<RunnerSpec> {
  match sub_m.get_one::<String>("runner") {
    Some(reference) => {
      if matches.get_one::<String>("chdir").is_some() {
        anyhow::bail!("use either --chdir or a runner reference, not both")
      }
      runner_from_ref(&parse_runner(reference)?)
    }
    None => resolve_runner(matches),
  }
}

/// The command tree. `dekit help` reads it too, so command pages show the
/// same arguments and flags the parser accepts.
pub fn cli() -> ClapCommand {
  let target_arg = |help: &'static str| Arg::new("target").help(help);
  let required_target = || {
    Arg::new("target")
      .required(true)
      .help("Task path, glob, or +tag")
  };
  let runner_ref_arg = || {
    Arg::new("runner")
      .help("Runner: host, project, or a path (default: the discovered runner)")
  };
  let view_name_arg = || {
    Arg::new("name")
      .long("name")
      .value_name("name")
      .required(true)
      .help("The view's name, as given to `dekit attach --name`")
  };
  // `--wait` on the verbs that start or stop tasks.
  let wait_args = |command: ClapCommand, until: &'static str| {
    command
      .arg(
        Arg::new("wait")
          .long("wait")
          .short('w')
          .action(clap::ArgAction::SetTrue)
          .help(until),
      )
      .arg(
        Arg::new("wait-timeout")
          .long("wait-timeout")
          .value_name("duration")
          .requires("wait")
          .help(
            "Give up waiting after this long, such as 30s or 5m (exit 124)",
          ),
      )
  };
  let until_ready = "Exit once the tasks are ready, or done for a job";
  let until_down = "Exit once the tasks are down";
  // Shared by `spawn` and `run`: a new task from a command line.
  let task_args = |command: ClapCommand| {
    command
      .arg(
        Arg::new("target")
          .required(true)
          .help("Task path (e.g. services/web)"),
      )
      .arg(
        Arg::new("cwd")
          .long("cwd")
          .help("Working directory for the task (default: current dir)"),
      )
      .arg(
        Arg::new("env")
          .long("env")
          .action(clap::ArgAction::Append)
          .help("Set an environment variable, KEY=VALUE (repeatable)"),
      )
      .arg(
        Arg::new("dep")
          .long("dep")
          .action(clap::ArgAction::Append)
          .help("Depend on existing tasks matching a target (repeatable)"),
      )
      .arg(
        Arg::new("tag")
          .long("tag")
          .action(clap::ArgAction::Append)
          .help("Tag the task (repeatable)"),
      )
      .arg(
        Arg::new("cmd")
          .required(true)
          .num_args(1..)
          .last(true)
          .help("Command to run"),
      )
  };
  let runner_command = ClapCommand::new("runner")
    .about("Manage independent runners")
    .subcommand_required(true)
    .arg_required_else_help(true)
    .subcommands([
      ClapCommand::new("run")
        .about("Run a runner in the foreground")
        .arg(
          Arg::new("dir")
            .long("dir")
            .required(true)
            .help("Canonical working root this runner manages"),
        )
        .arg(
          Arg::new("kind")
            .long("kind")
            .default_value("project")
            .value_parser(["project", "host"])
            .hide(true),
        )
        .arg(
          Arg::new("log-level")
            .long("log-level")
            .help("Diagnostic log level"),
        ),
      ClapCommand::new("resume")
        .about("Continue a runner from an upgrade snapshot")
        .hide(true)
        .arg(
          Arg::new("snapshot")
            .long("snapshot")
            .required(true)
            .help("Snapshot written by the previous image"),
        )
        .arg(
          Arg::new("check")
            .long("check")
            .action(clap::ArgAction::SetTrue)
            .help("Only validate the snapshot and config, then exit"),
        )
        .arg(
          Arg::new("log-level")
            .long("log-level")
            .help("Diagnostic log level"),
        ),
      ClapCommand::new("start")
        .about("Start the selected runner")
        .arg(runner_ref_arg()),
      ClapCommand::new("stop")
        .about("Stop the selected runner without saving its tasks")
        .arg(runner_ref_arg()),
      ClapCommand::new("upgrade")
        .about("Replace the running runner live with its selected kernel")
        .arg(runner_ref_arg())
        .arg(
          Arg::new("binary")
            .long("binary")
            .help("Binary to switch to (default: the selected kernel)"),
        )
        .arg(
          Arg::new("all")
            .long("all")
            .action(clap::ArgAction::SetTrue)
            .conflicts_with_all(["runner", "binary"])
            .help(
              "Upgrade every runner that runs an older version of this binary",
            ),
        ),
      ClapCommand::new("restart")
        .about("Restart the runner live, reloading dekit.yaml")
        .arg(runner_ref_arg()),
      ClapCommand::new("status")
        .about("Show selected runner status")
        .arg(runner_ref_arg()),
      ClapCommand::new("list").about("List published runner records"),
      ClapCommand::new("clean").about("Remove stale runtime records"),
    ]);
  clap::command!()
    .disable_help_subcommand(true)
    .subcommands([
      ClapCommand::new("attach")
        .about("Attach the terminal to a task's screen (default: the console)")
        .arg(target_arg("Task screen to attach to"))
        .arg(
          Arg::new("no-start")
            .long("no-start")
            .action(clap::ArgAction::SetTrue)
            .help("Fail if the runner is not running instead of starting it"),
        )
        .arg(
          Arg::new("name")
            .long("name")
            .value_name("name")
            .requires("target")
            .help("Attach as a named view, which `dekit view` can switch or detach"),
        )
        .arg(
          Arg::new("stay")
            .long("stay")
            .action(clap::ArgAction::SetTrue)
            .requires("target")
            .help("Stay attached when the task is removed (default with --name)"),
        ),
      wait_args(
        ClapCommand::new("up")
          .about("Start the runner if needed and the saved and autostart tasks")
          .arg(runner_ref_arg()),
        until_ready,
      ),
      ClapCommand::new("down")
        .about("Stop the runner, keeping the tasks for the next up")
        .arg(runner_ref_arg()),
      ClapCommand::new("reload")
        .about("Show what changed in the config, and with --yes take it")
        .arg(runner_ref_arg())
        .arg(
          Arg::new("yes")
            .long("yes")
            .short('y')
            .action(clap::ArgAction::SetTrue)
            .help("Take the config's changes, keeping what is set here"),
        )
        .arg(env_arg()),
      ClapCommand::new("tasks-diff")
        .about("Show what the tasks have otherwise than the config")
        .arg(runner_ref_arg())
        .arg(env_arg())
        .arg(
          Arg::new("agent")
            .long("agent")
            .action(clap::ArgAction::SetTrue)
            .help(
              "Print it for an agent that edits the config, env values included",
            ),
        ),
      ClapCommand::new("tasks-dump")
        .about("Print the tasks as they are now, as a config")
        .arg(target_arg("Task path, glob, or +tag (default: everything)"))
        .arg(env_arg()),
      task_args(
        ClapCommand::new("spawn").about("Add a task at a path and start it"),
      ),
      task_args(ClapCommand::new("run").about(
        "Run a command as a task in the foreground; removed when it exits",
      )),
      ClapCommand::new("ls")
        .about("List tasks")
        .arg(target_arg("Task path, glob, or +tag (default: everything)"))
        .arg(env_arg()),
      wait_args(
        ClapCommand::new("start")
          .about("Start tasks matching a target")
          .arg(required_target()),
        until_ready,
      ),
      wait_args(
        ClapCommand::new("stop")
          .about(
            "Unpin and stop tasks; each restarts if something still needs it",
          )
          .arg(required_target()),
        until_down,
      ),
      wait_args(
        ClapCommand::new("kill")
          .about("Like stop, but with an immediate hard kill")
          .arg(required_target()),
        until_down,
      ),
      wait_args(
        ClapCommand::new("veto")
          .about("Stop tasks and keep them stopped until started again")
          .arg(required_target()),
        until_down,
      ),
      wait_args(
        ClapCommand::new("restart")
          .about("Restart tasks matching a target")
          .arg(required_target()),
        until_ready,
      ),
      ClapCommand::new("wait")
        .about("Wait until tasks are ready, or until they have exited")
        .arg(required_target())
        .arg(
          Arg::new("for")
            .long("for")
            .value_name("condition")
            .value_parser(["ready", "exit"])
            .default_value("ready")
            .help("ready: ready, or done for a job; exit: ended, and won't start again by itself"),
        )
        .arg(
          Arg::new("timeout")
            .long("timeout")
            .value_name("duration")
            .help("Give up after this long, such as 30s or 5m (exit 124); 0 checks once"),
        ),
      ClapCommand::new("rm")
        .about("Remove tasks, killing running ones")
        .arg(required_target()),
      ClapCommand::new("why")
        .about("Explain why a task is (not) running")
        .arg(Arg::new("target").required(true).help("Task path")),
      ClapCommand::new("screen")
        .about("Print the current screen of a task")
        .arg(Arg::new("target").required(true).help("Task path")),
      ClapCommand::new("logs")
        .about("Print what tasks logged, and with -f follow it")
        .arg(
          Arg::new("target")
            .num_args(0..)
            .help("Task paths, globs, or +tags (default: everything)"),
        )
        .arg(
          Arg::new("follow")
            .long("follow")
            .short('f')
            .action(clap::ArgAction::SetTrue)
            .help("Keep printing new lines until Ctrl-C"),
        )
        .arg(
          Arg::new("lines")
            .long("lines")
            .short('n')
            .value_name("count")
            .default_value("100")
            .help("How many of the last lines to print first, or all"),
        )
        .arg(
          Arg::new("since")
            .long("since")
            .value_name("duration")
            .help("Only lines logged within this long, such as 10m or 2h"),
        )
        .arg(
          Arg::new("no-prefix")
            .long("no-prefix")
            .action(clap::ArgAction::SetTrue)
            .help("Leave out the task name before each line"),
        ),
      ClapCommand::new("view")
        .about("Switch, list and detach views: terminals attached with a name")
        .subcommand_required(true)
        // Unknown ones reach `view_verb`, for its hint.
        .allow_external_subcommands(true)
        .arg_required_else_help(true)
        .subcommands([
          ClapCommand::new("switch")
            .about("Show another task in a view")
            .arg(
              Arg::new("target")
                .required(true)
                .help("Task screen to show"),
            )
            .arg(view_name_arg()),
          ClapCommand::new("list")
            .about("List the views and the task each shows")
            .arg(runner_ref_arg()),
          ClapCommand::new("detach")
            .about("Detach a view")
            .arg(view_name_arg())
            .arg(runner_ref_arg()),
        ]),
      runner_command,
      ClapCommand::new("project")
        .about("List your projects, from the user config")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommands([ClapCommand::new("list")
          .about("List the known projects, running or not")]),
      ClapCommand::new("kernel")
        .about("Inspect kernel selection and manage the user default")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommands([
          ClapCommand::new("status")
            .about("Show the selected and user-default kernels"),
          ClapCommand::new("set-default")
            .about("Register the default dekit binary")
            .arg(Arg::new("path").help("Binary path (default: this binary)")),
          ClapCommand::new("clear-default")
            .about("Clear the registered default binary"),
        ]),
      ClapCommand::new("update")
        .about("Update dekit and the runners that run it")
        // Not "version": that id is clap's own --version flag.
        .arg(Arg::new("release").value_name("version").help(
          "Version to install: latest (default), canary, or one like 1.2.3",
        )),
      ClapCommand::new("mprocs")
        .about("Run the legacy mprocs CLI (mprocs.yaml, --ctl, etc.)")
        .disable_help_flag(true)
        .arg(
          Arg::new("args")
            .num_args(0..)
            .trailing_var_arg(true)
            .allow_hyphen_values(true),
        ),
      ClapCommand::new("help")
        .about("Show a documentation topic, or the index of topics")
        .arg(Arg::new("topic").num_args(0..).help(
          "A command (up, runner stop), a page (config, targets), or a tag",
        )),
      ClapCommand::new("completions")
        .about("Print shell completion script for bash, zsh, fish, or powershell")
        .arg(
          Arg::new("shell")
            .required(true)
            .value_parser(["bash", "zsh", "fish", "powershell", "pwsh"])
            .help("Target shell: bash, zsh, fish, or powershell"),
        ),
    ])
    .arg(
      Arg::new("chdir")
        .long("chdir")
        .short('C')
        .global(true)
        .help(
          "Explicit project root (default: nearest dekit.yaml, git repo, or package.json)",
        ),
    )
    .arg(
      Arg::new("json")
        .long("json")
        .global(true)
        .action(clap::ArgAction::SetTrue)
        .help("Emit machine-readable JSON instead of text"),
    )
    .arg(
      Arg::new("color")
        .long("color")
        .global(true)
        .value_name("when")
        .value_parser(["auto", "always", "never"])
        .default_value("auto")
        .help("When to color output: auto, always, or never"),
    )
    .arg(
      Arg::new("files")
        .action(clap::ArgAction::Append)
        .trailing_var_arg(true)
        .help("A .js script to run; with no command, attach to the console"),
    )
    .after_help(
      "Run `dekit help` for the documentation topics, `dekit help <command>`\n\
       for a command's page, and `dekit help targets` for the target syntax.",
    )
}

/// Adds `--help` footers pointing to `dekit help <cmd>` and applies color
/// preference before parsing CLI arguments.
fn cli_for_run(color: ColorMode) -> ClapCommand {
  fn annotate(cmd: ClapCommand, prefix: &str) -> ClapCommand {
    let mut cmd = if !prefix.is_empty() && !cmd.is_hide_set() {
      cmd.after_help(format!(
        "Run `dekit help {prefix}` for full documentation and examples."
      ))
    } else {
      cmd
    };
    let names: Vec<String> = cmd
      .get_subcommands()
      .map(|sub| sub.get_name().to_string())
      .collect();
    for name in names {
      if name == "mprocs" {
        continue;
      }
      let next = if prefix.is_empty() {
        name.clone()
      } else {
        format!("{prefix} {name}")
      };
      cmd = cmd.mut_subcommand(&name, |sub| annotate(sub, &next));
    }
    cmd
  }
  annotate(cli(), "").color(color.to_clap())
}

/// Runs the dekit CLI and returns its exit code. An error is reported
/// with the output settings the command ran with: what clap parsed, not
/// another reading of argv, where a script's or mprocs' own args may
/// look like dekit flags.
pub async fn dekit_main() -> i32 {
  // Text until the command line is parsed.
  let mut out = Output::new(ColorMode::Auto, false);
  match run(&mut out).await {
    Ok(()) => 0,
    Err(err) => out.report_error(&err),
  }
}

async fn run(out_slot: &mut Output) -> anyhow::Result<()> {
  // Started through an `mprocs` link: the same as `dekit mprocs`.
  let mut args = std::env::args_os();
  let name = args.next().map(PathBuf::from);
  if name.as_deref().and_then(Path::file_stem) == Some("mprocs".as_ref()) {
    let mut argv = vec!["mprocs".to_string()];
    for arg in args {
      argv.push(arg.into_string().map_err(|arg| {
        anyhow!("invalid UTF-8 in argument {}", arg.to_string_lossy())
      })?);
    }
    return crate::mprocs::mprocs::run_app(argv).await;
  }

  // Dynamic shell completion hook: bypass clap so `--help`, `-C`, `--json`,
  // etc. in the user's partial command line are inspected verbatim.
  let raw_args: Vec<String> =
    args.map(|a| a.to_string_lossy().into_owned()).collect();
  if raw_args.first().map(String::as_str) == Some("__complete") {
    completions::run_dynamic(&raw_args[1..]).await;
    return Ok(());
  }

  // Clap prints its own parse errors; only their color comes from argv.
  let pre_out = Output::detect_from_args(&raw_args);
  let matches = cli_for_run(pre_out.color_mode).get_matches();
  let json = matches.get_flag("json");
  let color_mode = matches
    .get_one::<String>("color")
    .and_then(|v| ColorMode::parse(v))
    .unwrap_or(ColorMode::Auto);
  *out_slot = Output::new(color_mode, json);
  let out = &*out_slot;

  if let Some(("mprocs", sub_m)) = matches.subcommand() {
    let args: Vec<String> = sub_m
      .get_many::<String>("args")
      .map(|vals| vals.cloned().collect())
      .unwrap_or_default();
    let mut argv = vec!["mprocs".to_string()];
    argv.extend(args);
    return crate::mprocs::mprocs::run_app(argv).await;
  }

  match matches.subcommand() {
    Some(("attach", sub_m)) => {
      let start = !sub_m.get_flag("no-start");
      match arg_target(sub_m)? {
        Some(typed) => {
          let (runner, target) = resolve_target(&matches, typed.clone())?;
          let name = sub_m.get_one::<String>("name").cloned();
          // Only a view can be shown another task.
          let stay = sub_m.get_flag("stay") || name.is_some();
          let args = AttachArgs {
            target,
            until_exit: false,
            name: name.clone(),
            stay,
          };
          if let Err(err) = attach(runner.clone(), args, start).await {
            if let Some(name) = name
              && err
                .downcast_ref::<RpcError>()
                .is_some_and(|e| e.code == codes::NAME_TAKEN)
            {
              return Err(
                CliError::new(format!("{err:#}"))
                  .with_code(codes::NAME_TAKEN)
                  .with_hint(format!(
                    "`dekit view switch {typed} --name {name}` shows the task in it."
                  ))
                  .into(),
              );
            }
            return Err(enrich_target_error(&runner, &typed, err).await);
          }
        }
        None => console(resolve_runner(&matches)?, start).await?,
      }
    }
    Some(("spawn", sub_m)) => {
      let target = arg_target(sub_m)?.expect("clap requires target");
      let (runner, target) = resolve_target(&matches, target)?;
      let name = target.to_string();
      let command = add_command(sub_m, target)?;
      let result =
        rpc_request(&runner, RpcRequest::Command(command), true).await?;
      if out.json {
        out.emit_json(&result)?;
      } else {
        out.writeln_stdout(&format!(
          "{} {}.",
          out.stdout.green("Spawned"),
          out.stdout.bold(&name)
        ))?;
      }
    }
    Some(("run", sub_m)) => {
      let target = arg_target(sub_m)?.expect("clap requires target");
      let (runner, target) = resolve_target(&matches, target)?;
      let command = add_command(sub_m, target.clone())?;
      rpc_request(&runner, RpcRequest::Command(command), true).await?;
      let (sender, receiver) = connect_client_socket(&runner, false).await?;
      // The runner reaps the task itself on exit (it is until_exit), so
      // a client that dies mid-run never leaks it.
      let args = AttachArgs {
        target: target.clone(),
        until_exit: true,
        name: None,
        stay: false,
      };
      match client_main(args, sender, receiver).await? {
        AttachEnd::TaskExited(state) => {
          std::process::exit(run_exit_code(state.as_ref()));
        }
        AttachEnd::Detached => {
          out.writeln_stderr(&format!(
            "Detached; {target} keeps running (remove with `dekit rm {target}`)."
          ));
        }
      }
    }
    Some(("ls", sub_m)) => {
      let target = arg_target(sub_m)?.unwrap_or_else(|| Target::glob("**"));
      let (runner, target) = resolve_target(&matches, target)?;
      let result = rpc_request(
        &runner,
        RpcRequest::Ls {
          target: Some(target),
        },
        false,
      )
      .await?;
      let mut result = result;
      if !sub_m.get_flag("env") {
        hide_task_env(&mut result);
      }
      print_task_list(result, out)?;
    }
    Some((
      verb @ ("start" | "stop" | "kill" | "veto" | "restart" | "rm"),
      sub_m,
    )) => {
      let typed = arg_target(sub_m)?.expect("clap requires target");
      let (runner, target) = resolve_target(&matches, typed.clone())?;
      let (command, done) = match verb {
        "start" => (Command::Start { target }, "Started"),
        "stop" => (Command::Stop { target }, "Stopped"),
        "kill" => (Command::Kill { target }, "Killed"),
        "veto" => (Command::Veto { target }, "Vetoed"),
        "restart" => (Command::Restart { target }, "Restarted"),
        _ => (Command::Remove { target }, "Removed"),
      };
      // A removal counts the folders it takes too.
      let (nouns, zero) = match verb {
        "rm" => (("task or folder", "tasks and folders"), "Nothing matched."),
        _ => (TASKS, "No tasks matched."),
      };
      if verb != "rm" && sub_m.get_flag("wait") {
        let timeout = sub_m.get_one::<String>("wait-timeout");
        let code = match wait_after(&runner, command, timeout, out).await {
          Ok(code) => code,
          Err(err) => {
            return Err(enrich_target_error(&runner, &typed, err).await);
          }
        };
        exit_with(code);
      } else {
        let spawn = command.starts_runner();
        let result =
          rpc_request(&runner, RpcRequest::Command(command), spawn).await?;
        let matched = print_acted(result, out, done, nouns, zero)?;
        if matched == 0 && !out.json {
          let suggestions = target_suggestions(&runner, &typed).await;
          let refs: Vec<&str> =
            suggestions.iter().map(String::as_str).collect();
          if let Some(hint) = did_you_mean_hint(&refs) {
            out.hint(&hint);
          }
        }
      }
    }
    Some(("wait", sub_m)) => {
      let typed = arg_target(sub_m)?.expect("clap requires target");
      let (runner, target) = resolve_target(&matches, typed.clone())?;
      let wait_for = match sub_m.get_one::<String>("for").map(String::as_str) {
        Some("exit") => WaitFor::Exit,
        _ => WaitFor::Ready,
      };
      let request = RpcRequest::Wait {
        target: Some(target),
        command: None,
        wait_for: Some(wait_for),
        timeout_ms: timeout_ms(
          sub_m.get_one::<String>("timeout").map(String::as_str),
        )?,
      };
      let code = match cli_wait(&runner, request, false, out).await {
        Ok(code) => code,
        Err(err) => {
          return Err(enrich_target_error(&runner, &typed, err).await);
        }
      };
      exit_with(code);
    }
    Some(("why", sub_m)) => {
      let typed = arg_target(sub_m)?.expect("clap requires target");
      let (runner, target) = resolve_target(&matches, typed.clone())?;
      let result =
        match rpc_request(&runner, RpcRequest::Why { target }, false).await {
          Ok(result) => result,
          Err(err) => {
            return Err(enrich_target_error(&runner, &typed, err).await);
          }
        };
      print_why(result, out)?;
    }
    Some(("screen", sub_m)) => {
      let typed = arg_target(sub_m)?.expect("clap requires target");
      let (runner, target) = resolve_target(&matches, typed.clone())?;
      let result = match rpc_request(
        &runner,
        RpcRequest::Screen { target },
        false,
      )
      .await
      {
        Ok(result) => result,
        Err(err) => {
          return Err(enrich_target_error(&runner, &typed, err).await);
        }
      };
      let screen: ScreenResult = serde_json::from_value(result)?;
      if out.json {
        out.emit_json(&screen)?;
      } else if out.stdout.color {
        out.write_stdout(&screen.screen)?;
        // Reset terminal attributes after printing
        out.writeln_stdout(crate::term::vt::emit::SGR_RESET)?;
      } else {
        // The task's colors follow `--color` too; a blank kept for its
        // background is only a trailing space without it.
        let text = crate::term::ansi::plain_text(&screen.screen);
        for line in text.split('\n') {
          out.writeln_stdout(line.trim_end())?;
        }
      }
    }
    Some(("logs", sub_m)) => {
      let typed = arg_targets(sub_m)?;
      let single_typed = (typed.len() == 1).then(|| typed[0].clone());
      let (runner, targets) = resolve_targets(&matches, typed)?;
      let lines = match sub_m.get_one::<String>("lines").map(String::as_str) {
        Some("all") | None => None,
        Some(count) => Some(count.parse().map_err(|_| {
          anyhow!("--lines takes a count or `all`, not `{count}`")
        })?),
      };
      let since_ms = (sub_m.get_one::<String>("since"))
        .map(|since| crate::config::duration::parse_duration(since))
        .transpose()?
        .map(|since| since.as_millis() as u64);
      let args = LogsArgs {
        targets,
        follow: sub_m.get_flag("follow"),
        lines,
        since_ms,
        prefix: !sub_m.get_flag("no-prefix"),
        json,
        color: out.stdout.color,
      };
      if let Err(err) = cli_logs(&runner, args).await {
        if let Some(typed) = single_typed {
          return Err(enrich_target_error(&runner, &typed, err).await);
        }
        return Err(err);
      }
    }
    Some(("up", sub_m)) => {
      let runner = arg_runner(&matches, sub_m)?;
      if sub_m.get_flag("wait") {
        let timeout = sub_m.get_one::<String>("wait-timeout");
        exit_with(wait_after(&runner, Command::Up, timeout, out).await?);
      } else {
        let result =
          rpc_request(&runner, RpcRequest::Command(Command::Up), true).await?;
        print_acted(result, out, "Started", TASKS, "Nothing to start.")?;
      }
    }
    Some(("reload", sub_m)) => {
      let runner = arg_runner(&matches, sub_m)?;
      let apply = sub_m.get_flag("yes");
      let result =
        rpc_request(&runner, RpcRequest::Reload { apply, plan: None }, false)
          .await?;
      let mut result: ReloadResult = serde_json::from_value(result)?;
      if !sub_m.get_flag("env") {
        for field in result.plan.changes.iter_mut().flat_map(|c| &mut c.fields)
        {
          hide_env(&field.key, &mut field.was);
          hide_env(&field.key, &mut field.config);
        }
      }
      if out.json {
        out.emit_json(&result)?;
      } else {
        print_reload(&result, out)?;
      }
    }
    Some(("tasks-diff", sub_m)) => {
      let runner = arg_runner(&matches, sub_m)?;
      let result =
        rpc_request(&runner, RpcRequest::TasksDiff {}, false).await?;
      let diff: TasksDiff = serde_json::from_value(result)?;
      let agent = sub_m.get_flag("agent");
      // An agent is to write the values.
      let diff = match agent || sub_m.get_flag("env") {
        true => diff,
        false => diff.hidden(),
      };
      if out.json {
        out.emit_json(&diff)?;
      } else if agent {
        out.write_stdout(&diff.for_agent())?;
      } else if diff.tasks.is_empty() {
        out.writeln_stdout(&out.stdout.dim(TasksDiff::NOTHING))?;
      } else {
        out.write_stdout(&diff.render(&out.stdout))?;
      }
    }
    Some(("tasks-dump", sub_m)) => {
      let target = arg_target(sub_m)?;
      let all = target.is_none();
      let typed = target.unwrap_or_else(|| Target::glob("**"));
      let (runner, target) = resolve_target(&matches, typed.clone())?;
      let request = RpcRequest::Ls {
        target: Some(target),
      };
      let result = rpc_request(&runner, request, false).await?;
      let list: TaskListResult = serde_json::from_value(result)?;
      let mut dump = TasksDump::of(&list.tasks, &runner.root)?;
      if dump.tasks.is_empty() && !all {
        let suggestions = target_suggestions(&runner, &typed).await;
        let refs: Vec<&str> = suggestions.iter().map(String::as_str).collect();
        let mut err =
          CliError::new(format!("no task a config can have matches '{typed}'"))
            .with_code(codes::NO_MATCH);
        if let Some(hint) = did_you_mean_hint(&refs) {
          err = err.with_hint(hint);
        }
        return Err(err.into());
      }
      if !sub_m.get_flag("env") && dump.hide_env() {
        out.hint("env variable values are hidden; pass `--env` to show them");
      }
      if out.json {
        out.emit_json(&dump)?;
      } else {
        out.write_stdout(&dump.text())?;
      }
    }
    Some(("down", sub_m)) => {
      let runner = arg_runner(&matches, sub_m)?;
      let stopped = shutdown_runner(&runner, Command::Down).await?;
      if out.json {
        out.emit_json(&serde_json::json!({ "stopped": stopped }))?;
      } else if stopped {
        out.writeln_stdout(
          "Runner stopped; `dekit up` brings the tasks back.",
        )?;
      } else {
        out.writeln_stdout(&out.stdout.dim("Runner is not running."))?;
      }
    }
    Some(("help", sub_m)) => {
      let words: Vec<String> = sub_m
        .get_many::<String>("topic")
        .map(|values| values.cloned().collect())
        .unwrap_or_default();
      crate::help::help::run(&words, out)?;
    }
    Some(("completions", sub_m)) => {
      let shell_name = sub_m
        .get_one::<String>("shell")
        .expect("clap requires shell");
      let shell = Shell::parse(shell_name)
        .ok_or_else(|| anyhow!("unsupported shell `{shell_name}`"))?;
      completions::print_script(shell, out)?;
    }
    Some(("view", sub_m)) => {
      let (verb, verb_m) = sub_m.subcommand().expect("clap requires a verb");
      view_verb(&matches, verb, verb_m, out).await?;
    }
    Some(("runner", sub_m)) => match sub_m.subcommand() {
      Some(("run", run_m)) => {
        let dir = run_m.get_one::<String>("dir").unwrap();
        let root = dunce::canonicalize(dir)
          .map_err(|err| anyhow!("invalid runner root `{dir}`: {err}"))?;
        let kind = run_m
          .get_one::<String>("kind")
          .and_then(|kind| RunnerKind::from_name(kind))
          .unwrap_or(RunnerKind::Project);
        let runner = RunnerSpec::exact(kind, &root)?;
        let log_level =
          run_m.get_one::<String>("log-level").map(String::as_str);
        run_server(runner, log_level).await?;
      }
      Some(("resume", sub_m)) => {
        #[cfg(unix)]
        {
          crate::upgrade::resume::resume(crate::upgrade::resume::ResumeArgs {
            snapshot: PathBuf::from(
              sub_m.get_one::<String>("snapshot").expect("required"),
            ),
            check: sub_m.get_flag("check"),
            log_level: sub_m.get_one::<String>("log-level").cloned(),
          })
          .await?;
        }
        #[cfg(not(unix))]
        {
          let _ = sub_m;
          anyhow::bail!("live upgrade is not available on this platform");
        }
      }
      Some(("start", sub_m)) => {
        let runner = arg_runner(&matches, sub_m)?;
        start_runner(&runner, out).await?;
      }
      Some(("upgrade", sub_m)) if sub_m.get_flag("all") => {
        upgrade_all(out).await?;
      }
      Some(("upgrade", sub_m)) => {
        let runner = arg_runner(&matches, sub_m)?;
        let binary = match sub_m.get_one::<String>("binary") {
          Some(path) => dunce::canonicalize(path)
            .map_err(|err| anyhow!("invalid binary `{path}`: {err}"))?,
          None => resolve_kernel_binary(&runner)?,
        };
        let record = running_record(&runner)?;
        if Path::new(&record.binary) == binary && !out.json {
          out.warning(&format!(
            "runner already runs {}; switching live anyway",
            binary.display()
          ));
        }
        let result = switch_runner(&runner, &binary).await?;
        if out.json {
          out.emit_json(&result)?;
        } else {
          out.writeln_stdout(&format!(
            "{} to dekit {} ({}).",
            out.stdout.green("Runner upgraded live"),
            result.version,
            binary.display()
          ))?;
        }
      }
      Some(("restart", sub_m)) => {
        let runner = arg_runner(&matches, sub_m)?;
        let binary = PathBuf::from(running_record(&runner)?.binary);
        let result = switch_runner(&runner, &binary).await?;
        if out.json {
          out.emit_json(&result)?;
        } else {
          out.writeln_stdout(&format!(
            "{} (dekit {}).",
            out.stdout.green("Runner restarted live"),
            result.version
          ))?;
        }
      }
      Some(("stop", sub_m)) => {
        let runner = arg_runner(&matches, sub_m)?;
        let stopped = shutdown_runner(&runner, Command::Quit).await?;
        // A save left by an earlier down would bring the tasks back.
        let mut removed_saved = false;
        if !stopped {
          match std::fs::remove_file(lockfile::saved_path(&runner)?) {
            Ok(()) => removed_saved = true,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
              anyhow::bail!("Runner is not running.")
            }
            Err(err) => anyhow::bail!("cannot remove the saved tasks: {err}"),
          }
        }
        if out.json {
          out.emit_json(&serde_json::json!({
            "stopped": stopped,
            "removed_saved": removed_saved,
          }))?;
        } else if stopped {
          out.writeln_stdout(
            "Runner stopped. Tasks were not saved; `dekit down` keeps them.",
          )?;
        } else {
          out.writeln_stdout(
            "Runner is not running; removed its saved tasks, so the next start is fresh.",
          )?;
        }
      }
      Some(("status", sub_m)) => {
        let runner = arg_runner(&matches, sub_m)?;
        let state = lockfile::get_runner_state(&runner)?;
        let selected = resolve_kernel_binary(&runner);
        if out.json {
          let selected_path = selected.as_ref().ok();
          let selected_error =
            selected.as_ref().err().map(|err| format!("{err:#}"));
          let record_value = |record: &lockfile::RunnerRecord,
                              running: bool| {
            let restart_required = running
              && selected_path
                .is_some_and(|path| upgrade_hint(record, path).is_some());
            let mut map = record_json(record);
            map.insert(
              "status".to_string(),
              if running { "running" } else { "stale" }.into(),
            );
            map.insert("restart_required".to_string(), restart_required.into());
            serde_json::Value::Object(map)
          };
          let mut value = match state {
            lockfile::RunnerState::Ready(record) => record_value(&record, true),
            lockfile::RunnerState::Stale(record) => {
              record_value(&record, false)
            }
            lockfile::RunnerState::Starting => {
              serde_json::json!({"status": "starting"})
            }
            lockfile::RunnerState::Failed(error) => {
              serde_json::json!({"status": "failed", "error": error})
            }
            lockfile::RunnerState::Absent => {
              serde_json::json!({"status": "absent"})
            }
          };
          let map = value.as_object_mut().expect("status is an object");
          map.insert(
            "selected_binary".to_string(),
            serde_json::to_value(selected_path)?,
          );
          map.insert(
            "selection_error".to_string(),
            serde_json::to_value(&selected_error)?,
          );
          out.emit_json(&value)?;
        } else {
          let style = &out.stdout;
          match state {
            lockfile::RunnerState::Ready(record) => {
              let mut kv = KvList::new();
              kv.push("Status", style.runner_state("running"));
              kv.push("PID", record.owner.pid.to_string());
              kv.push("Version", &record.version);
              kv.push("Kernel", &record.binary);
              kv.push("Socket", &record.socket);
              // The selection is part of the report, not a failure of it.
              let note = match &selected {
                Ok(selected) => upgrade_hint(&record, selected),
                Err(error) => {
                  kv.push(
                    "Kernel selection error",
                    style.red(&format!("{error:#}")),
                  );
                  None
                }
              };
              out.writeln_stdout(&kv.render(style))?;
              if let Some(note) = note {
                out.writeln_stdout(&style.yellow(&note))?;
              }
              print_warnings_with(&record.warnings, out);
            }
            lockfile::RunnerState::Stale(record) => {
              let mut kv = KvList::new();
              kv.push("Status", style.runner_state("stale"));
              kv.push("PID", record.owner.pid.to_string());
              kv.push("Version", &record.version);
              kv.push("Kernel", &record.binary);
              kv.push("Socket", &record.socket);
              out.writeln_stdout(&kv.render(style))?;
              out.hint("run `dekit runner clean` to remove stale records");
            }
            lockfile::RunnerState::Starting => {
              out.writeln_stdout(&style.runner_state("starting"))?;
            }
            lockfile::RunnerState::Failed(error) => {
              out.writeln_stdout(&format!(
                "{}: {error}",
                style.red("Runner failed to start")
              ))?;
            }
            lockfile::RunnerState::Absent => {
              out.writeln_stdout(&style.dim("No runner."))?;
            }
          }
        }
      }
      Some(("list", _sub_m)) => {
        let runners = lockfile::list_runners()?;
        if out.json {
          let arr: Vec<_> = runners.iter().map(runner_json).collect();
          out.emit_json(&arr)?;
        } else if runners.is_empty() {
          out.writeln_stdout(&out.stdout.dim("No runners found."))?;
        } else {
          let style = &out.stdout;
          let mut table = Table::new();
          for d in &runners {
            let status = if d.is_running { "running" } else { "stale" };
            let pid = format!("pid {}", d.contents.owner.pid);
            let ver = format!("v{}", d.contents.version);
            table.row(vec![
              Cell::styled(status, style.runner_state(status)),
              Cell::styled(
                d.contents.kind.as_str(),
                style.dim(d.contents.kind.as_str()),
              ),
              Cell::plain(&d.contents.root),
              Cell::styled(&d.contents.socket, style.dim(&d.contents.socket)),
              Cell::styled(&pid, style.dim(&pid)),
              Cell::styled(&ver, style.dim(&ver)),
            ]);
          }
          out.writeln_stdout(&table.render())?;
        }
      }
      Some(("clean", _sub_m)) => {
        let count = lockfile::cleanup_all_stale()?;
        if out.json {
          out.emit_json(&serde_json::json!({ "removed": count }))?;
        } else {
          let noun = if count == 1 { "record" } else { "records" };
          out.writeln_stdout(&format!(
            "Removed {count} stale runtime {noun}."
          ))?;
        }
      }
      _ => unreachable!("clap enforces a runner subcommand"),
    },
    Some(("project", sub_m)) => project_command(sub_m, out)?,
    Some(("kernel", sub_m)) => match sub_m.subcommand() {
      Some(("status", _)) => {
        let runner = resolve_runner(&matches)?;
        let selected = resolve_kernel_binary(&runner);
        let default = read_default_binary()?;
        let record = match lockfile::get_runner_state(&runner)? {
          lockfile::RunnerState::Ready(record) => Some(record),
          _ => None,
        };
        let hint = match (&record, &selected) {
          (Some(record), Ok(selected)) => upgrade_hint(record, selected),
          _ => None,
        };
        let restart_required = hint.is_some();
        let active = record.map(|record| PathBuf::from(record.binary));
        if out.json {
          out.emit_json(&serde_json::json!({
            "selected": selected.as_ref().ok(),
            "selection_error": selected.as_ref().err().map(|err| format!("{err:#}")),
            "default": default,
            "active": active,
            "restart_required": restart_required,
          }))?;
        } else {
          let style = &out.stdout;
          let mut kv = KvList::new();
          match &selected {
            Ok(path) => kv.push("Selected", path.display().to_string()),
            Err(error) => {
              kv.push("Selected", style.red(&format!("error ({error:#})")));
            }
          }
          match active {
            Some(path) => kv.push("Active", path.display().to_string()),
            None => kv.push("Active", style.dim("not running")),
          }
          match default {
            Some(path) => kv.push("Default", path.display().to_string()),
            None => kv.push("Default", style.dim("not registered")),
          }
          out.writeln_stdout(&kv.render(style))?;
          if let Some(hint) = hint {
            out.writeln_stdout(&style.yellow(&hint))?;
          }
        }
      }
      Some(("set-default", set_m)) => {
        let path = set_m
          .get_one::<String>("path")
          .map(PathBuf::from)
          .unwrap_or(std::env::current_exe()?);
        let path = set_default_binary(&path)?;
        if out.json {
          out.emit_json(&serde_json::json!({ "default": path }))?;
        } else {
          out.writeln_stdout(&format!(
            "Default dekit kernel: {}",
            path.display()
          ))?;
        }
      }
      Some(("clear-default", _)) => {
        clear_default_binary()?;
        if out.json {
          out.emit_json(&serde_json::json!({ "cleared": true }))?;
        } else {
          out.writeln_stdout("Default dekit kernel cleared.")?;
        }
      }
      _ => unreachable!("clap enforces a kernel subcommand"),
    },
    Some(("update", sub_m)) => {
      let version = sub_m.get_one::<String>("release").map(String::as_str);
      crate::dekit::update::update(version, out)?;
    }
    Some((arg, _sub_m)) => {
      return Err(unknown_command_error(arg).into());
    }
    None => {
      let paths = matches
        .get_many::<String>("files")
        .map(|p| p.collect::<Vec<_>>())
        .unwrap_or_default();

      if let Some(first) = paths.first() {
        // .js
        if is_script(Path::new(first)) {
          let src = std::fs::read_to_string(first)
            .map_err(|err| anyhow::anyhow!("{first}: {err}"))?;

          // A standalone script runs anywhere; std.dekit calls fail
          // lazily if there is no runner to act on.
          let vm = JsVm::new(resolve_runner(&matches).ok()).await?;
          let root = vm
            .eval_file(Path::new(first.as_str()), src.as_bytes())
            .await?;

          rquickjs::AsyncContext::async_with(&vm.context, async |ctx| {
            run_module_main(&ctx, &root).await
          })
          .await?;
        } else {
          return Err(unknown_command_error(first).into());
        }
      } else {
        // No args: `attach`, with an `up` first when the runner is not
        // running yet.
        let runner = resolve_runner(&matches)?;
        match lockfile::get_runner_state(&runner)? {
          lockfile::RunnerState::Ready(_) => {}
          lockfile::RunnerState::Absent
          | lockfile::RunnerState::Starting
          | lockfile::RunnerState::Stale(_)
          | lockfile::RunnerState::Failed(_) => {
            rpc_request(&runner, RpcRequest::Command(Command::Up), true)
              .await?;
          }
        }
        console(runner, true).await?;
      }
    }
  }

  Ok(())
}

/// Builds a helpful error for an unrecognized top-level argument, distinguishing
/// mistyped subcommands (with `did you mean`) from unsupported files.
fn unknown_command_error(input: &str) -> CliError {
  let path = Path::new(input);
  let looks_like_file = path.exists()
    || input.contains('/')
    || input.contains('\\')
    || path.extension().is_some();
  if looks_like_file {
    return CliError::new(format!("unsupported file `{input}`"))
      .with_exit_code(2)
      .with_hint(
        "pass a `.js` script to run it, or run `dekit --help` to list commands",
      );
  }
  let cmd = cli();
  let names: Vec<&str> = cmd
    .get_subcommands()
    .filter(|s| !s.is_hide_set())
    .map(|s| s.get_name())
    .collect();
  let suggestions = suggest_closest(input, names, 3);
  let mut err =
    CliError::new(format!("unknown command `{input}`")).with_exit_code(2);
  if let Some(hint) = did_you_mean_hint(&suggestions) {
    err = err.with_hint(hint);
  }
  err.with_hint("run `dekit --help` to see available commands")
}

async fn run_module_main(
  ctx: &rquickjs::Ctx<'_>,
  root: &rquickjs::Persistent<rquickjs::Object<'static>>,
) -> anyhow::Result<()> {
  let m = map_js_error(
    ctx,
    root.clone().restore(ctx),
    "Failed to restore module namespace",
  )?;
  // `main` is optional: the module has already run to the end.
  if !map_js_error(
    ctx,
    m.contains_key("main"),
    "Failed to read exported `main`",
  )? {
    return Ok(());
  }
  let main = map_js_error(
    ctx,
    m.get::<_, rquickjs::Value>("main"),
    "Failed to read exported `main`",
  )?;

  let val = match main.type_of() {
    rquickjs::Type::Constructor => map_js_error(
      ctx,
      main
        .into_constructor()
        .expect("Type checked as constructor")
        .call::<_, rquickjs::Value>(()),
      "Error while calling exported constructor `main`",
    )?,
    rquickjs::Type::Function => map_js_error(
      ctx,
      main
        .into_function()
        .expect("Type checked as function")
        .call(()),
      "Error while calling exported function `main`",
    )?,
    t => anyhow::bail!("Exported `main` is not a function ({}).", t.as_str()),
  };

  if let Some(promise) = val.into_promise() {
    map_js_error(
      ctx,
      promise.into_future::<rquickjs::Value<'_>>().await,
      "Unhandled rejection in exported `main`",
    )?;
  }
  Ok(())
}

fn map_js_error<T>(
  ctx: &rquickjs::Ctx<'_>,
  result: rquickjs::Result<T>,
  scope: &str,
) -> anyhow::Result<T> {
  result.catch(ctx).map_err(|err| anyhow!("{scope}:\n{err}"))
}

#[cfg(test)]
mod tests {
  use super::{format_task_list, unknown_command_error};
  use crate::dekit::output::{ColorMode, StreamStyle};
  use crate::kernel::task::TaskId;
  use crate::protocol::{
    RpcState, RpcTaskInfo,
    rpc::{RpcProgress, RpcProgressState},
  };

  fn sample_task(path: &str, progress: Option<RpcProgress>) -> RpcTaskInfo {
    RpcTaskInfo {
      id: TaskId(1),
      path: path.to_string(),
      label: None,
      kind: Some("job".to_string()),
      state: RpcState {
        state: "running".to_string(),
        exit_code: None,
        signal: None,
        reason: None,
        wanted: true,
        live: true,
      },
      spec: None,
      changes: None,
      base: None,
      origin: None,
      progress,
      run: 0,
      last: None,
    }
  }

  #[test]
  fn ls_aligns_columns_and_includes_progress_percent_when_set() {
    let plain = StreamStyle::plain();
    assert_eq!(
      format_task_list(&[sample_task("build", None)], &plain),
      "build  running"
    );
    assert_eq!(
      format_task_list(
        &[
          sample_task("db", None),
          sample_task(
            "services/build",
            Some(RpcProgress {
              state: RpcProgressState::Normal,
              value: Some(42),
            })
          ),
        ],
        &plain
      ),
      "db              running\nservices/build  running  42%"
    );
    assert_eq!(
      format_task_list(
        &[sample_task(
          "build",
          Some(RpcProgress {
            state: RpcProgressState::Indeterminate,
            value: None,
          })
        )],
        &plain
      ),
      "build  running  0%"
    );
  }

  #[test]
  fn ls_colors_states_when_color_is_enabled() {
    let colored = StreamStyle::new(ColorMode::Always, false, true);
    let out = format_task_list(&[sample_task("build", None)], &colored);
    assert!(out.contains("\x1b["), "{out}");
    assert!(out.starts_with("build  "), "{out}");
  }

  #[test]
  fn unknown_command_suggests_similar_subcommand() {
    let err = unknown_command_error("statr");
    assert_eq!(err.exit_code, 2);
    assert!(
      err.hints.iter().any(|h| h.contains("`start`")),
      "{:?}",
      err.hints
    );
  }
}
