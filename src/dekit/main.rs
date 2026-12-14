use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::anyhow;
use clap::{Arg, Command as ClapCommand};
use rquickjs::CatchResultExt;
use tokio::time::{Instant, sleep};
use unicode_width::UnicodeWidthStr;

use crate::{
  attach_client::{AttachEnd, client_main},
  command::Command,
  config::task::is_script,
  console::{
    app::{self as console, Setup},
    host::{Ended, run_on_terminal},
    link::{Link, socket_connector},
  },
  dekit::{
    logs_client::{LogsArgs, cli_logs},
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
    WaitFor, rpc::UpgradeResult,
  },
  reload::{ChangeKind, ReloadResult},
  runner::{
    RunnerKind, RunnerSpec, clear_default_binary, lockfile,
    read_default_binary, resolve_kernel_binary, set_default_binary,
    socket::connect_client_socket,
  },
  spec::{HIDDEN_VALUE, hide_env},
  target::{Runner, Target, parse_runner},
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
  json: bool,
  verb: &str,
  nouns: (&str, &str),
  zero: &str,
) -> anyhow::Result<()> {
  if json {
    println!("{}", serde_json::to_string(&result)?);
    return Ok(());
  }
  let acted: ActResult = serde_json::from_value(result)?;
  match acted.matched {
    0 => println!("{}", zero),
    1 => println!("{} 1 {}.", verb, nouns.0),
    n => println!("{} {} {}.", verb, n, nouns.1),
  }
  Ok(())
}

const TASKS: (&str, &str) = ("task", "tasks");

fn format_task_line(t: &crate::protocol::RpcTaskInfo) -> String {
  match t.progress {
    Some(p) => format!(
      "{}\t{}\t{}%",
      t.path,
      human_state(&t.state),
      p.value.unwrap_or(0).min(100)
    ),
    None => format!("{}\t{}", t.path, human_state(&t.state)),
  }
}

fn print_task_list(
  result: serde_json::Value,
  json: bool,
) -> anyhow::Result<()> {
  let list: TaskListResult = serde_json::from_value(result)?;
  if json {
    println!("{}", serde_json::to_string(&list)?);
  } else if list.tasks.is_empty() {
    println!("No tasks.");
  } else {
    for t in &list.tasks {
      println!("{}", format_task_line(t));
    }
  }
  Ok(())
}

fn print_why(result: serde_json::Value, json: bool) -> anyhow::Result<()> {
  let why: RpcWhy = serde_json::from_value(result)?;
  if json {
    println!("{}", serde_json::to_string(&why)?);
    return Ok(());
  }
  println!("{}: {}", why.path, human_state(&why.state));
  println!("  wanted: {}", why.state.wanted);
  // Wanted and not supported: a dep holds it back, as an ended run is
  // supported. Not live, the dep won't get ready by itself.
  if why.state.wanted && !why.supported {
    if why.state.live {
      println!("  waiting: a dependency is not ready yet");
    } else {
      println!("  blocked: a dependency won't get ready by itself");
    }
  }
  if why.vetoed {
    println!("  vetoed: yes (start it to clear)");
  }
  println!("  pinned: {}", why.pinned);
  if why.saved_pin {
    println!("  started at the last `dekit down`; `dekit up` starts it again");
  }
  if !why.required_by.is_empty() {
    println!("  required by: {}", why.required_by.join(", "));
  }
  if why.attempts > 0 {
    println!("  restart attempts: {}", why.attempts);
  }
  if !why.deps.is_empty() {
    println!("  deps:");
    let pad = why.deps.iter().map(|d| d.path.width()).max().unwrap_or(0) + 2;
    for dep in &why.deps {
      let mut notes = Vec::new();
      if !dep.state.wanted {
        notes.push("not wanted");
      }
      if !dep.satisfied {
        notes.push("not satisfied");
      }
      let notes = if notes.is_empty() {
        String::new()
      } else {
        format!(" ({})", notes.join(", "))
      };
      println!(
        "    {}{}{}{}",
        dep.path,
        " ".repeat(pad - dep.path.width()),
        human_state(&dep.state),
        notes
      );
    }
  }
  Ok(())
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
async fn upgrade_all(json: bool) -> anyhow::Result<()> {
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
      eprintln!("{note}");
    } else if !json {
      println!("{note}");
    }
    results.push(serde_json::json!({
      "kind": record.kind,
      "root": root,
      "result": result,
      "version": if result == "upgraded" { version } else { was },
      "error": error,
    }));
  }
  if json {
    println!("{}", serde_json::to_string(&results)?);
  } else if results.is_empty() {
    println!("No runners are running.");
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

async fn start_runner(runner: &RunnerSpec) -> anyhow::Result<()> {
  match lockfile::get_runner_state(runner)? {
    lockfile::RunnerState::Ready(record) => {
      println!("Runner already running (pid={}).", record.owner.pid);
      return Ok(());
    }
    lockfile::RunnerState::Absent
    | lockfile::RunnerState::Starting
    | lockfile::RunnerState::Stale(_)
    | lockfile::RunnerState::Failed(_) => {}
  };
  let connection = connect_client_socket(runner, true).await?;
  drop(connection);
  println!("Runner started for {}.", runner.root.display());
  match lockfile::get_runner_state(runner)? {
    lockfile::RunnerState::Ready(record) => print_warnings(&record.warnings),
    lockfile::RunnerState::Absent
    | lockfile::RunnerState::Starting
    | lockfile::RunnerState::Stale(_)
    | lockfile::RunnerState::Failed(_) => {}
  }
  Ok(())
}

pub fn print_warnings(warnings: &[String]) {
  for warning in warnings {
    eprintln!("Warning: {warning}");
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
fn print_reload(result: &ReloadResult) {
  let ReloadResult {
    plan,
    applied,
    errors,
  } = result;
  let taken = |apply: bool, failed: bool| match (failed, apply, applied) {
    (true, _, _) => "failed",
    (false, true, true) => "taken",
    (false, true, false) => "to take",
    (false, false, _) => "kept as is",
  };
  if plan.len() == 0 {
    println!("Nothing new in the config.");
  }
  for change in &plan.changes {
    let mut line = format!("  {} {}", change.kind.mark(), change.path);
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
      line.push_str(&format!("  ({note})"));
    }
    println!("{line}  [{}]", taken(change.apply, change.failed));
  }
  if let Some(order) = &plan.order {
    let taken = taken(order.apply, false);
    println!("  ↕ the config reordered its tasks  [{taken}]");
  }
  for error in errors {
    eprintln!("Error: {error}");
  }
  let to_take = plan.changes.iter().any(|change| change.apply)
    || plan.order.as_ref().is_some_and(|order| order.apply);
  if !applied && to_take {
    println!("`dekit reload --yes` takes these; the console picks one by one.");
  }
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

/// Attaches the terminal to `target`'s screen on `runner`.
async fn attach(
  runner: RunnerSpec,
  target: Target,
  start: bool,
) -> anyhow::Result<()> {
  let (sender, receiver) = connect_client_socket(&runner, start).await?;
  client_main(target, false, sender, receiver).await?;
  Ok(())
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
  json: bool,
) -> anyhow::Result<i32> {
  let start_runner = command.starts_runner();
  let request = RpcRequest::Wait {
    target: None,
    command: Some(command),
    wait_for: None,
    timeout_ms: timeout_ms(timeout.map(String::as_str))?,
  };
  cli_wait(runner, request, start_runner, json).await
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

/// `resolve_target` for each of the `target` args, which must all be on
/// one runner; none is the discovered runner.
fn resolve_targets(
  matches: &clap::ArgMatches,
  sub_m: &clap::ArgMatches,
) -> anyhow::Result<(RunnerSpec, Vec<Target>)> {
  let mut runner = None;
  let mut targets = Vec::new();
  for arg in sub_m.get_many::<String>("target").into_iter().flatten() {
    let (on, target) = resolve_target(matches, arg.parse()?)?;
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

fn runner_from_ref(runner: &Runner) -> anyhow::Result<RunnerSpec> {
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
fn project_command(sub_m: &clap::ArgMatches, json: bool) -> anyhow::Result<()> {
  let Some(("list", _)) = sub_m.subcommand() else {
    anyhow::bail!("expected a subcommand after `dekit project` (list)");
  };
  let listed = crate::runner::projects::read()?;
  let running: Vec<PathBuf> = lockfile::list_runners()?
    .into_iter()
    .filter(|info| info.is_running && info.contents.kind == RunnerKind::Project)
    .map(|info| PathBuf::from(info.contents.root))
    .collect();
  if json {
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
    println!(
      "{}",
      serde_json::json!({ "projects": list, "warnings": listed.warnings })
    );
    return Ok(());
  }
  if listed.projects.is_empty() {
    println!(
      "No projects are listed. Add roots, or '~/dev/*' for every dir in ~/dev, to `projects:` in the user config."
    );
  }
  let name_w = (listed.projects.iter())
    .map(|project| project.name.width())
    .max()
    .unwrap_or(0);
  for project in &listed.projects {
    let state = if running.contains(&project.root) {
      "running"
    } else {
      "stopped"
    };
    let from = (project.from.as_ref())
      .map(|from| format!("  (from {from})"))
      .unwrap_or_default();
    let pad = name_w - project.name.width();
    println!(
      "{}{}  {state:7}  {}{from}",
      project.name,
      " ".repeat(pad),
      listed.tilde(&project.root),
    );
  }
  for warning in &listed.warnings {
    eprintln!("warning: {warning}");
  }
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
      runner_command,
      ClapCommand::new("project")
        .about("List your projects, from the user config")
        .subcommands([ClapCommand::new("list")
          .about("List the known projects, running or not")]),
      ClapCommand::new("kernel")
        .about("Inspect kernel selection and manage the user default")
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

pub async fn dekit_main() -> anyhow::Result<()> {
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

  let matches = cli().get_matches();
  let json = matches.get_flag("json");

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
        Some(target) => {
          let (runner, target) = resolve_target(&matches, target)?;
          attach(runner, target, start).await?;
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
      if json {
        println!("{}", serde_json::to_string(&result)?);
      } else {
        println!("Spawned {}.", name);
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
      match client_main(target.clone(), true, sender, receiver).await? {
        AttachEnd::TaskExited(state) => {
          std::process::exit(run_exit_code(state.as_ref()));
        }
        AttachEnd::Detached => {
          eprintln!(
            "Detached; {target} keeps running (remove with `dekit rm {target}`)."
          );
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
      print_task_list(result, json)?;
    }
    Some((
      verb @ ("start" | "stop" | "kill" | "veto" | "restart" | "rm"),
      sub_m,
    )) => {
      let target = arg_target(sub_m)?.expect("clap requires target");
      let (runner, target) = resolve_target(&matches, target)?;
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
        exit_with(wait_after(&runner, command, timeout, json).await?);
      } else {
        let spawn = command.starts_runner();
        let result =
          rpc_request(&runner, RpcRequest::Command(command), spawn).await?;
        print_acted(result, json, done, nouns, zero)?;
      }
    }
    Some(("wait", sub_m)) => {
      let target = arg_target(sub_m)?.expect("clap requires target");
      let (runner, target) = resolve_target(&matches, target)?;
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
      exit_with(cli_wait(&runner, request, false, json).await?);
    }
    Some(("why", sub_m)) => {
      let target = arg_target(sub_m)?.expect("clap requires target");
      let (runner, target) = resolve_target(&matches, target)?;
      let result =
        rpc_request(&runner, RpcRequest::Why { target }, false).await?;
      print_why(result, json)?;
    }
    Some(("screen", sub_m)) => {
      let target = arg_target(sub_m)?.expect("clap requires target");
      let (runner, target) = resolve_target(&matches, target)?;
      let result =
        rpc_request(&runner, RpcRequest::Screen { target }, false).await?;
      let screen: ScreenResult = serde_json::from_value(result)?;
      if json {
        println!("{}", serde_json::to_string(&screen)?);
      } else {
        print!("{}", screen.screen);
        // Reset terminal attributes after printing
        println!("{}", crate::term::vt::emit::SGR_RESET);
      }
    }
    Some(("logs", sub_m)) => {
      let (runner, targets) = resolve_targets(&matches, sub_m)?;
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
      };
      cli_logs(&runner, args).await?;
    }
    Some(("up", sub_m)) => {
      let runner = arg_runner(&matches, sub_m)?;
      if sub_m.get_flag("wait") {
        let timeout = sub_m.get_one::<String>("wait-timeout");
        exit_with(wait_after(&runner, Command::Up, timeout, json).await?);
      } else {
        let result =
          rpc_request(&runner, RpcRequest::Command(Command::Up), true).await?;
        print_acted(result, json, "Started", TASKS, "Nothing to start.")?;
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
      if json {
        println!("{}", serde_json::to_string(&result)?);
      } else {
        print_reload(&result);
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
      if json {
        println!("{}", serde_json::to_string(&diff)?);
      } else if agent {
        print!("{}", diff.for_agent());
      } else if diff.tasks.is_empty() {
        println!("{}", TasksDiff::NOTHING);
      } else {
        print!("{}", diff.text());
      }
    }
    Some(("tasks-dump", sub_m)) => {
      let target = arg_target(sub_m)?;
      let all = target.is_none();
      let target = target.unwrap_or_else(|| Target::glob("**"));
      let (runner, target) = resolve_target(&matches, target)?;
      let request = RpcRequest::Ls {
        target: Some(target.clone()),
      };
      let result = rpc_request(&runner, request, false).await?;
      let list: TaskListResult = serde_json::from_value(result)?;
      let mut dump = TasksDump::of(&list.tasks, &runner.root)?;
      if dump.tasks.is_empty() && !all {
        anyhow::bail!("no task a config can have matches '{target}'");
      }
      if !sub_m.get_flag("env") && dump.hide_env() {
        eprintln!("The values of env variables are hidden; --env shows them.");
      }
      if json {
        println!("{}", serde_json::to_string(&dump)?);
      } else {
        print!("{}", dump.text());
      }
    }
    Some(("down", sub_m)) => {
      let runner = arg_runner(&matches, sub_m)?;
      let stopped = shutdown_runner(&runner, Command::Down).await?;
      if json {
        println!("{}", serde_json::json!({ "stopped": stopped }));
      } else if stopped {
        println!("Runner stopped; `dekit up` brings the tasks back.");
      } else {
        println!("Runner is not running.");
      }
    }
    Some(("help", sub_m)) => {
      let words: Vec<String> = sub_m
        .get_many::<String>("topic")
        .map(|values| values.cloned().collect())
        .unwrap_or_default();
      crate::help::help::run(&words, json)?;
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
        start_runner(&runner).await?;
      }
      Some(("upgrade", sub_m)) if sub_m.get_flag("all") => {
        upgrade_all(json).await?;
      }
      Some(("upgrade", sub_m)) => {
        let runner = arg_runner(&matches, sub_m)?;
        let binary = match sub_m.get_one::<String>("binary") {
          Some(path) => dunce::canonicalize(path)
            .map_err(|err| anyhow!("invalid binary `{path}`: {err}"))?,
          None => resolve_kernel_binary(&runner)?,
        };
        let record = running_record(&runner)?;
        if Path::new(&record.binary) == binary {
          eprintln!(
            "Runner already runs {}; switching live anyway.",
            binary.display()
          );
        }
        let result = switch_runner(&runner, &binary).await?;
        if matches.get_flag("json") {
          println!("{}", serde_json::to_string(&result)?);
        } else {
          println!(
            "Runner upgraded live to dekit {} ({}).",
            result.version,
            binary.display()
          );
        }
      }
      Some(("restart", sub_m)) => {
        let runner = arg_runner(&matches, sub_m)?;
        let binary = PathBuf::from(running_record(&runner)?.binary);
        let result = switch_runner(&runner, &binary).await?;
        if matches.get_flag("json") {
          println!("{}", serde_json::to_string(&result)?);
        } else {
          println!("Runner restarted live (dekit {}).", result.version);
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
        if json {
          println!(
            "{}",
            serde_json::json!({
              "stopped": stopped,
              "removed_saved": removed_saved,
            })
          );
        } else if stopped {
          println!(
            "Runner stopped. Tasks were not saved; `dekit down` keeps them."
          );
        } else {
          println!(
            "Runner is not running; removed its saved tasks, so the next start is fresh."
          );
        }
      }
      Some(("status", sub_m)) => {
        let runner = arg_runner(&matches, sub_m)?;
        let state = lockfile::get_runner_state(&runner)?;
        let selected = resolve_kernel_binary(&runner);
        if matches.get_flag("json") {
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
          println!("{}", serde_json::to_string(&value)?);
        } else {
          match state {
            lockfile::RunnerState::Ready(record) => {
              println!(
                "[running] pid={} socket={} version={} kernel={}",
                record.owner.pid, record.socket, record.version, record.binary,
              );
              match &selected {
                Ok(selected) => {
                  if let Some(hint) = upgrade_hint(&record, selected) {
                    println!("{hint}");
                  }
                }
                Err(error) => println!("Kernel selection error: {error:#}"),
              }
              print_warnings(&record.warnings);
            }
            lockfile::RunnerState::Stale(record) => println!(
              "[stale] pid={} socket={} version={} kernel={}",
              record.owner.pid, record.socket, record.version, record.binary,
            ),
            lockfile::RunnerState::Starting => println!("Runner is starting."),
            lockfile::RunnerState::Failed(error) => {
              println!("Runner failed to start: {error}")
            }
            lockfile::RunnerState::Absent => println!("No runner."),
          }
        }
      }
      Some(("list", _sub_m)) => {
        let runners = lockfile::list_runners()?;
        if matches.get_flag("json") {
          let arr: Vec<_> = runners.iter().map(runner_json).collect();
          println!("{}", serde_json::to_string(&arr)?);
        } else if runners.is_empty() {
          println!("No runners found.");
        } else {
          for d in &runners {
            let status = if d.is_running { "running" } else { "stale" };
            println!(
              "[{}] {} pid={} root={} socket={} version={}",
              status,
              d.contents.kind.as_str(),
              d.contents.owner.pid,
              d.contents.root,
              d.contents.socket,
              d.contents.version,
            );
          }
        }
      }
      Some(("clean", _sub_m)) => {
        let count = lockfile::cleanup_all_stale()?;
        println!("Removed {} stale runtime record(s).", count);
      }
      _ => {
        anyhow::bail!(
          "expected a subcommand after `dekit runner` (run, start, stop, upgrade, status, list, clean)"
        );
      }
    },
    Some(("project", sub_m)) => project_command(sub_m, json)?,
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
        if json {
          println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
              "selected": selected.as_ref().ok(),
              "selection_error": selected.as_ref().err().map(|err| format!("{err:#}")),
              "default": default,
              "active": active,
              "restart_required": restart_required,
            }))?
          );
        } else {
          match &selected {
            Ok(path) => println!("Selected: {}", path.display()),
            Err(error) => println!("Selected: error ({error:#})"),
          }
          match active {
            Some(path) => println!("Active:   {}", path.display()),
            None => println!("Active:   not running"),
          }
          match default {
            Some(path) => println!("Default:  {}", path.display()),
            None => println!("Default:  not registered"),
          }
          if let Some(hint) = hint {
            println!("{hint}");
          }
        }
      }
      Some(("set-default", set_m)) => {
        let path = set_m
          .get_one::<String>("path")
          .map(PathBuf::from)
          .unwrap_or(std::env::current_exe()?);
        let path = set_default_binary(&path)?;
        println!("Default dekit kernel: {}", path.display());
      }
      Some(("clear-default", _)) => {
        clear_default_binary()?;
        println!("Default dekit kernel cleared.");
      }
      _ => anyhow::bail!(
        "expected `status`, `set-default`, or `clear-default` after `dekit kernel`"
      ),
    },
    Some(("update", sub_m)) => {
      let version = sub_m.get_one::<String>("release").map(String::as_str);
      crate::dekit::update::update(version, json)?;
    }
    Some((arg, _sub_m)) => {
      anyhow::bail!("unknown command: {}", arg);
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
          anyhow::bail!(
            "unknown command or unsupported file: `{}` (expected a subcommand or a .js script)",
            first
          );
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
  use super::format_task_line;
  use crate::kernel::task::TaskId;
  use crate::protocol::{
    RpcState, RpcTaskInfo,
    rpc::{RpcProgress, RpcProgressState},
  };

  fn sample_task(progress: Option<RpcProgress>) -> RpcTaskInfo {
    RpcTaskInfo {
      id: TaskId(1),
      path: "build".to_string(),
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
  fn ls_line_includes_progress_percent_when_set() {
    assert_eq!(format_task_line(&sample_task(None)), "build\trunning");
    assert_eq!(
      format_task_line(&sample_task(Some(RpcProgress {
        state: RpcProgressState::Normal,
        value: Some(42),
      }))),
      "build\trunning\t42%"
    );
    assert_eq!(
      format_task_line(&sample_task(Some(RpcProgress {
        state: RpcProgressState::Indeterminate,
        value: None,
      }))),
      "build\trunning\t0%"
    );
  }
}
