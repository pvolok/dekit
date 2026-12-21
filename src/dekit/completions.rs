//! Static and dynamic shell completions for bash, zsh, fish, and PowerShell.
//!
//! `dekit completions <shell>` prints a small shell hook that invokes
//! `dekit __complete <n> <words...>` on Tab. Keeping completion logic inside the
//! binary means subcommands, flags, help topics, known projects, and live
//! runner tasks/tags all stay in sync automatically.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{Arg, ArgAction, Command as ClapCommand};

use crate::config::task::{AUTOSTART_TAG, DYNAMIC_TAG};
use crate::dekit::main::runner_from_ref;
use crate::dekit::output::Output;
use crate::dekit::rpc_client::rpc_request;
use crate::protocol::{RpcRequest, TaskListResult, rpc::ViewsResult};
use crate::runner::{RunnerKind, RunnerSpec, lockfile, projects};
use crate::target::{Runner, Target, parse_runner};

/// Supported shells for `dekit completions <shell>`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Shell {
  Bash,
  Zsh,
  Fish,
  PowerShell,
}

impl Shell {
  pub fn parse(name: &str) -> Option<Self> {
    match name {
      "bash" => Some(Shell::Bash),
      "zsh" => Some(Shell::Zsh),
      "fish" => Some(Shell::Fish),
      "powershell" | "pwsh" => Some(Shell::PowerShell),
      _ => None,
    }
  }

  pub fn name(self) -> &'static str {
    match self {
      Shell::Bash => "bash",
      Shell::Zsh => "zsh",
      Shell::Fish => "fish",
      Shell::PowerShell => "powershell",
    }
  }
}

/// Prints the shell integration script for `shell`.
pub fn print_script(shell: Shell, out: &Output) -> anyhow::Result<()> {
  let script = match shell {
    Shell::Bash => BASH_SCRIPT,
    Shell::Zsh => ZSH_SCRIPT,
    Shell::Fish => FISH_SCRIPT,
    Shell::PowerShell => POWERSHELL_SCRIPT,
  };
  if out.json {
    out.emit_json(&serde_json::json!({
      "shell": shell.name(),
      "script": script,
    }))
  } else {
    out.write_stdout(script)
  }
}

/// One completion candidate (`value` + optional short `description`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Candidate {
  pub value: String,
  pub desc: String,
}

impl Candidate {
  fn new(value: impl Into<String>, desc: impl Into<String>) -> Self {
    Candidate {
      value: value.into(),
      desc: desc.into(),
    }
  }
}

/// Completion result emitted by `dekit __complete`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CompletionResult {
  pub candidates: Vec<Candidate>,
  pub files: bool,
  pub dirs: bool,
  pub nospace: bool,
}

/// Runs `dekit __complete <n> <words...>` and writes candidates to stdout.
/// Errors are swallowed so Tab completion never pollutes the user's prompt.
pub async fn run_dynamic(args: &[String]) {
  let Some(words) = completion_words(args) else {
    return;
  };
  let root = crate::dekit::main::cli();
  let result = complete(&root, &words).await;
  let out = Output::new(crate::dekit::output::ColorMode::Never, false);
  for cand in &result.candidates {
    let line = if cand.desc.is_empty() {
      cand.value.clone()
    } else {
      // Collapse any newlines/tabs in descriptions so the protocol stays 1 line.
      let desc = cand.desc.replace(['\t', '\r', '\n'], " ");
      format!("{}\t{}", cand.value, desc)
    };
    let _ = out.writeln_stdout(&line);
  }
  if result.dirs {
    let _ = out.writeln_stdout(":dirs");
  }
  if result.files {
    let _ = out.writeln_stdout(":files");
  }
  if result.nospace {
    let _ = out.writeln_stdout(":nospace");
  }
}

/// The words of `__complete <n> <words...>`: `n` words before the cursor,
/// then the current word. Shells drop an empty current word (Windows
/// PowerShell passes no empty argument to a program, fish expands an empty
/// `(commandline -ct)` to nothing), so `n` is what tells it was there.
fn completion_words(args: &[String]) -> Option<Vec<String>> {
  let (n, words) = args.split_first()?;
  let n: usize = n.parse().ok()?;
  let mut words = words.to_vec();
  match words.len() {
    len if len == n => words.push(String::new()),
    len if len == n + 1 => {}
    _ => return None,
  }
  Some(words)
}

/// Computes completions for `words` (everything after `dekit`, with the last
/// element being the current word prefix, possibly empty).
pub async fn complete(
  root: &ClapCommand,
  words: &[String],
) -> CompletionResult {
  let (prev, current) = match words.split_last() {
    Some((last, rest)) => (rest, last.as_str()),
    None => (&[][..], ""),
  };

  let mut cmd: &ClapCommand = root;
  let mut cmd_path: Vec<&str> = Vec::new();
  let mut chdir: Option<String> = None;
  let mut used_args: HashSet<String> = HashSet::new();
  let mut expecting_arg: Option<&Arg> = None;
  let mut positional_args: Vec<String> = Vec::new();
  let mut after_double_dash = false;

  for word in prev {
    if after_double_dash {
      continue;
    }
    if let Some(arg) = expecting_arg.take() {
      if arg.get_id() == "chdir" {
        chdir = Some(word.clone());
      }
      continue;
    }
    if word == "--" {
      after_double_dash = true;
      continue;
    }
    if let Some(long_flag) = word.strip_prefix("--") {
      if let Some((name, val)) = long_flag.split_once('=') {
        if let Some(arg) = find_long_arg(root, cmd, name) {
          used_args.insert(arg.get_id().to_string());
          if arg.get_id() == "chdir" {
            chdir = Some(val.to_string());
          }
        }
      } else if let Some(arg) = find_long_arg(root, cmd, long_flag) {
        used_args.insert(arg.get_id().to_string());
        if arg.get_action().takes_values() {
          expecting_arg = Some(arg);
        }
      }
      continue;
    }
    if word.starts_with('-') && word.len() > 1 {
      let short_str = &word[1..];
      let mut chars = short_str.chars();
      if let Some(first) = chars.next()
        && let Some(arg) = find_short_arg(root, cmd, first)
      {
        used_args.insert(arg.get_id().to_string());
        if arg.get_action().takes_values() {
          let rest: String = chars.collect();
          if rest.is_empty() {
            expecting_arg = Some(arg);
          } else if arg.get_id() == "chdir" {
            chdir = Some(rest);
          }
        }
      }
      continue;
    }
    // Check if this token enters a subcommand.
    if positional_args.is_empty()
      && let Some(sub) = cmd.find_subcommand(word)
    {
      cmd = sub;
      cmd_path.push(sub.get_name());
      continue;
    }
    positional_args.push(word.clone());
  }

  // After `--` (e.g. `dekit run foo -- <cmd>`), defer to shell file/command completion.
  if after_double_dash {
    return CompletionResult {
      files: true,
      ..Default::default()
    };
  }

  let task = positional_args.first().map_or("", String::as_str);
  // The runner of the view a `view` verb acts on: the target's
  // for `switch`, the one given for `detach`.
  let view_runner = match cmd_path.as_slice() {
    ["view", "switch"] => Some(runner_prefix(task)),
    ["view", "detach"] => Some(positional_args.first().map(String::as_str)),
    _ => None,
  };

  // Case 1: Completing the value of the preceding flag.
  if let Some(arg) = expecting_arg {
    if arg.get_id() == "name"
      && let Some(runner) = view_runner
    {
      return complete_views(current, chdir.as_deref(), runner, None).await;
    }
    return complete_arg_value(arg, current, chdir.as_deref(), task, None)
      .await;
  }

  // Case 2: Completing `--flag=value`.
  if let Some(rest) = current.strip_prefix("--")
    && let Some((name, val)) = rest.split_once('=')
    && let Some(arg) = find_long_arg(root, cmd, name)
  {
    let prefix = format!("--{name}=");
    if arg.get_id() == "name"
      && let Some(runner) = view_runner
    {
      let chdir = chdir.as_deref();
      return complete_views(val, chdir, runner, Some(&prefix)).await;
    }
    return complete_arg_value(arg, val, chdir.as_deref(), task, Some(&prefix))
      .await;
  }

  // Case 3: Completing a flag name.
  if current.starts_with('-') {
    return complete_flags(root, cmd, &used_args, current);
  }

  // Case 4: Completing subcommands and/or positional arguments.
  let mut result = CompletionResult::default();
  let has_visible_subs = cmd.get_subcommands().any(|sub| !sub.is_hide_set());

  if positional_args.is_empty() && has_visible_subs {
    for sub in cmd.get_subcommands().filter(|sub| !sub.is_hide_set()) {
      let name = sub.get_name();
      if name.starts_with(current) {
        let desc = sub.get_about().map(|a| a.to_string()).unwrap_or_default();
        result.candidates.push(Candidate::new(name, desc));
      }
    }
  }

  // Root command also accepts a `.js` file path.
  if cmd_path.is_empty()
    && (current.starts_with('.')
      || current.starts_with('/')
      || current.starts_with('~')
      || current.contains(".js"))
  {
    result.files = true;
  }

  // Positional completions for the matched command.
  if let Some(pos) = complete_positional(
    &cmd_path,
    &positional_args,
    current,
    chdir.as_deref(),
    &used_args,
  )
  .await
  {
    result.candidates.extend(pos.candidates);
    result.files |= pos.files;
    result.dirs |= pos.dirs;
    result.nospace |= pos.nospace;
  }

  result
}

fn find_long_arg<'a>(
  root: &'a ClapCommand,
  cmd: &'a ClapCommand,
  name: &str,
) -> Option<&'a Arg> {
  cmd
    .get_arguments()
    .find(|arg| arg.get_long() == Some(name))
    .or_else(|| {
      root
        .get_arguments()
        .find(|arg| arg.is_global_set() && arg.get_long() == Some(name))
    })
}

fn find_short_arg<'a>(
  root: &'a ClapCommand,
  cmd: &'a ClapCommand,
  short: char,
) -> Option<&'a Arg> {
  cmd
    .get_arguments()
    .find(|arg| arg.get_short() == Some(short))
    .or_else(|| {
      root
        .get_arguments()
        .find(|arg| arg.is_global_set() && arg.get_short() == Some(short))
    })
}

fn is_repeatable(arg: &Arg) -> bool {
  matches!(arg.get_action(), ArgAction::Append | ArgAction::Count)
}

fn complete_flags(
  root: &ClapCommand,
  cmd: &ClapCommand,
  used: &HashSet<String>,
  current: &str,
) -> CompletionResult {
  let mut result = CompletionResult::default();
  let mut seen = HashSet::new();

  let args = cmd
    .get_arguments()
    .chain(root.get_arguments().filter(|arg| arg.is_global_set()));

  for arg in args {
    if arg.is_positional() || arg.is_hide_set() {
      continue;
    }
    let id = arg.get_id().as_str();
    if !seen.insert(id.to_string()) {
      continue;
    }
    if used.contains(id) && !is_repeatable(arg) {
      continue;
    }
    let desc = arg.get_help().map(|h| h.to_string()).unwrap_or_default();

    if let Some(long) = arg.get_long() {
      let flag = format!("--{long}");
      if flag.starts_with(current) {
        result.candidates.push(Candidate::new(flag, desc.clone()));
      }
    }
    if current.len() <= 2
      && !current.starts_with("--")
      && let Some(short) = arg.get_short()
    {
      let flag = format!("-{short}");
      if flag.starts_with(current) {
        result.candidates.push(Candidate::new(flag, desc));
      }
    }
  }

  for (flag, desc) in [("--help", "Print help"), ("-h", "Print short help")] {
    if flag.starts_with(current)
      && (!flag.starts_with('-')
        || current.starts_with("--") == flag.starts_with("--")
        || current == "-")
    {
      result.candidates.push(Candidate::new(flag, desc));
    }
  }

  result
}

async fn complete_arg_value(
  arg: &Arg,
  current: &str,
  chdir: Option<&str>,
  task: &str,
  value_prefix: Option<&str>,
) -> CompletionResult {
  let wrap = |val: &str| match value_prefix {
    Some(p) => format!("{p}{val}"),
    None => val.to_string(),
  };

  let mut result = CompletionResult::default();
  let possible = arg.get_possible_values();
  if !possible.is_empty() {
    for val in possible {
      let name = val.get_name();
      if name.starts_with(current) {
        let desc = val.get_help().map(|h| h.to_string()).unwrap_or_default();
        result.candidates.push(Candidate::new(wrap(name), desc));
      }
    }
    return result;
  }

  match arg.get_id().as_str() {
    "chdir" => {
      for cand in project_dir_candidates(current) {
        result
          .candidates
          .push(Candidate::new(wrap(&cand.value), cand.desc));
      }
      result.dirs = true;
    }
    "cwd" | "dir" => {
      result.dirs = true;
    }
    "binary" | "snapshot" => {
      result.files = true;
    }
    "dep" => {
      let targets =
        complete_targets(current, chdir, TargetMode::Dependency(task)).await;
      for cand in targets.candidates {
        result
          .candidates
          .push(Candidate::new(wrap(&cand.value), cand.desc));
      }
      result.nospace = targets.nospace;
    }
    "tag" => {
      if let Ok(runner) = resolve_completion_runner(chdir, runner_prefix(task))
        && let Some(list) = fetch_tasks(&runner, None).await
      {
        for tag in explicit_tags(&list) {
          if tag.starts_with(current) {
            result
              .candidates
              .push(Candidate::new(wrap(&tag), "existing tag"));
          }
        }
      }
    }
    "lines" => {
      for (v, d) in [
        ("all", "All buffered lines"),
        ("50", "Last 50 lines"),
        ("100", "Last 100 lines"),
        ("500", "Last 500 lines"),
      ] {
        if v.starts_with(current) {
          result.candidates.push(Candidate::new(wrap(v), d));
        }
      }
    }
    "since" | "timeout" | "wait-timeout" => {
      for v in ["10s", "30s", "1m", "5m", "10m", "1h"] {
        if v.starts_with(current) {
          result.candidates.push(Candidate::new(wrap(v), "duration"));
        }
      }
    }
    _ => {}
  }

  result
}

/// The names of a runner's views.
async fn complete_views(
  current: &str,
  chdir: Option<&str>,
  runner: Option<&str>,
  value_prefix: Option<&str>,
) -> CompletionResult {
  let mut result = CompletionResult::default();
  let Ok(runner) = resolve_completion_runner(chdir, runner) else {
    return result;
  };
  if !matches!(
    lockfile::get_runner_state(&runner),
    Ok(lockfile::RunnerState::Ready(_))
  ) {
    return result;
  }
  let fut = rpc_request(&runner, RpcRequest::Views {}, false);
  let Ok(Ok(value)) =
    tokio::time::timeout(Duration::from_millis(150), fut).await
  else {
    return result;
  };
  let Ok(listed) = serde_json::from_value::<ViewsResult>(value) else {
    return result;
  };
  for view in listed.views {
    if view.name.starts_with(current) {
      let desc = match view.task {
        Some(task) => format!("shows {}", task.path),
        None => "its task was removed".to_string(),
      };
      let value = format!("{}{}", value_prefix.unwrap_or(""), view.name);
      result.candidates.push(Candidate::new(value, desc));
    }
  }
  result
}

async fn complete_positional(
  cmd_path: &[&str],
  positional_args: &[String],
  current: &str,
  chdir: Option<&str>,
  used_args: &HashSet<String>,
) -> Option<CompletionResult> {
  let positional_count = positional_args.len();
  match cmd_path {
    ["completions"] if positional_count == 0 => {
      let mut res = CompletionResult::default();
      for (sh, desc) in [
        ("bash", "Bash completion script"),
        ("zsh", "Zsh completion script"),
        ("fish", "Fish completion script"),
        ("powershell", "PowerShell completion script"),
      ] {
        if sh.starts_with(current) {
          res.candidates.push(Candidate::new(sh, desc));
        }
      }
      Some(res)
    }
    ["help"] => Some(complete_help_topics(positional_args, current)),
    ["update"] if positional_count == 0 => {
      let mut res = CompletionResult::default();
      for (v, desc) in [
        ("latest", "Latest stable release"),
        ("canary", "Latest canary build"),
      ] {
        if v.starts_with(current) {
          res.candidates.push(Candidate::new(v, desc));
        }
      }
      Some(res)
    }
    ["kernel", "set-default"] if positional_count == 0 => {
      Some(CompletionResult {
        files: true,
        ..Default::default()
      })
    }
    ["up"]
    | ["down"]
    | ["reload"]
    | ["tasks-diff"]
    | [
      "runner",
      "start" | "stop" | "upgrade" | "restart" | "status",
    ]
    | ["view", "list" | "detach"]
      if positional_count == 0
        && chdir.is_none()
        && !used_args.contains("all") =>
    {
      Some(complete_runners(current))
    }
    ["logs"] => Some(
      complete_targets(current, chdir, TargetMode::Logs(positional_args)).await,
    ),
    ["ls"]
    | ["start"]
    | ["stop"]
    | ["kill"]
    | ["veto"]
    | ["restart"]
    | ["wait"]
    | ["rm"]
    | ["tasks-dump"]
      if positional_count == 0 =>
    {
      Some(complete_targets(current, chdir, TargetMode::Selection).await)
    }
    ["why"] | ["screen"] | ["attach"] | ["view", "switch"]
      if positional_count == 0 =>
    {
      Some(complete_targets(current, chdir, TargetMode::Single).await)
    }
    _ => None,
  }
}

fn complete_help_topics(
  prev_topics: &[String],
  current: &str,
) -> CompletionResult {
  let mut res = CompletionResult::default();
  let Ok(docs) = crate::help::load() else {
    return res;
  };
  // A topic name may span words (`runner stop`): offer the next word of
  // the names that start with the words typed so far.
  let typed: String =
    prev_topics.iter().map(|word| format!("{word} ")).collect();
  let mut seen = HashSet::new();
  for (name, topic) in crate::help::help::names(&docs) {
    if let Some(rest) = name.strip_prefix(&typed)
      && !rest.contains(' ')
      && rest.starts_with(current)
      && seen.insert(rest.to_string())
    {
      res.candidates.push(Candidate::new(rest, &topic.summary));
    }
  }
  res
}

fn complete_runners(current: &str) -> CompletionResult {
  let mut res = CompletionResult::default();
  for (name, desc) in [
    ("project", "Nearest project runner"),
    ("host", "Machine-wide host runner"),
  ] {
    if name.starts_with(current) {
      res.candidates.push(Candidate::new(name, desc));
    }
  }
  res.candidates.extend(
    project_dir_candidates(current)
      .into_iter()
      .filter(|c| matches!(parse_runner(&c.value), Ok(Runner::Path(_)))),
  );
  res.dirs = matches!(parse_runner(current), Ok(Runner::Path(_)));
  res
}

fn project_dir_candidates(current: &str) -> Vec<Candidate> {
  let mut out = Vec::new();
  let mut seen = HashSet::new();
  if let Ok(runners) = lockfile::list_runners() {
    for info in runners {
      if info.contents.kind == RunnerKind::Project && info.is_running {
        let root = info.contents.root;
        if root.starts_with(current) && seen.insert(root.clone()) {
          out.push(Candidate::new(root, "running project"));
        }
      }
    }
  }
  if let Ok(listed) = projects::read() {
    for project in &listed.projects {
      let tilde = listed.tilde(&project.root);
      if tilde.starts_with(current) && seen.insert(tilde.clone()) {
        out.push(Candidate::new(tilde, format!("project {}", project.name)));
      }
    }
  }
  out
}

fn runner_prefix(task: &str) -> Option<&str> {
  task.rsplit_once("::").map(|(r, _)| r)
}

fn resolve_completion_runner(
  chdir: Option<&str>,
  prefix: Option<&str>,
) -> anyhow::Result<RunnerSpec> {
  if let Some(prefix) = prefix {
    anyhow::ensure!(chdir.is_none(), "runner qualifier conflicts with --chdir");
    return runner_from_ref(&parse_runner(prefix)?);
  }
  if let Some(dir) = chdir {
    return RunnerSpec::project(&typed_path(dir)?);
  }
  if let Some(root) = std::env::var_os(crate::runner::ENV_RUNNER_ROOT) {
    let kind = match std::env::var(crate::runner::ENV_RUNNER_KIND) {
      Ok(kind) => RunnerKind::from_name(&kind).unwrap_or(RunnerKind::Project),
      Err(_) => RunnerKind::Project,
    };
    return RunnerSpec::exact(kind, Path::new(&root));
  }
  RunnerSpec::discover(&std::env::current_dir()?)
}

/// A path as typed on the line being completed: the shell expands `~`
/// only when it runs the command, so completion does it here.
fn typed_path(path: &str) -> anyhow::Result<PathBuf> {
  let home = crate::runner::home_dir();
  projects::untilde(path, home.as_deref())
    .ok_or_else(|| anyhow::anyhow!("no home directory"))
}

/// Fetches the task list from a running runner with a short timeout; never
/// starts a runner.
async fn fetch_tasks(
  runner: &RunnerSpec,
  target: Option<Target>,
) -> Option<TaskListResult> {
  // Quick lockfile check so we don't even touch sockets if absent/stale.
  match lockfile::get_runner_state(runner) {
    Ok(lockfile::RunnerState::Ready(_)) => {}
    _ => return None,
  }
  let fut = rpc_request(runner, RpcRequest::Ls { target }, false);
  let value = tokio::time::timeout(Duration::from_millis(150), fut)
    .await
    .ok()?
    .ok()?;
  serde_json::from_value(value).ok()
}

fn explicit_tags(list: &TaskListResult) -> BTreeSet<String> {
  list
    .tasks
    .iter()
    .filter_map(|task| task.spec.as_ref())
    .flat_map(|spec| spec.strings("tags"))
    .collect()
}

/// Target selectors also match tags assigned by the runner. Only the
/// explicit tags above are useful as values for `spawn --tag`.
pub(crate) fn collect_tags(list: &TaskListResult) -> BTreeSet<String> {
  let mut tags = explicit_tags(list);
  for task in &list.tasks {
    let Some(spec) = &task.spec else { continue };
    if task.origin.is_none() {
      tags.insert(DYNAMIC_TAG.to_string());
    }
    if spec.get("autostart").and_then(|v| v.as_bool()) == Some(true) {
      tags.insert(AUTOSTART_TAG.to_string());
    }
  }
  tags
}

enum TargetMode<'a> {
  Single,
  Selection,
  Logs(&'a [String]),
  Dependency(&'a str),
}

async fn complete_targets(
  current: &str,
  chdir: Option<&str>,
  mode: TargetMode<'_>,
) -> CompletionResult {
  let mut res = CompletionResult::default();
  let selectors = matches!(mode, TargetMode::Selection | TargetMode::Logs(_));
  let previous = match mode {
    TargetMode::Logs(args) => args,
    _ => &[][..],
  };
  let (typed, local) = match current.rsplit_once("::") {
    Some(_) if matches!(mode, TargetMode::Dependency(_)) || chdir.is_some() => {
      return res;
    }
    Some((r, rest)) => (Some(r), rest),
    None => (None, current),
  };

  // Logs resolve each argument independently, so repeat the first target's
  // qualifier. Dependencies use their task's runner without naming it.
  let qualifier =
    typed.or_else(|| previous.first().and_then(|s| runner_prefix(s)));
  let selected = match mode {
    TargetMode::Dependency(task) => runner_prefix(task),
    _ => qualifier,
  };
  if !matches!(mode, TargetMode::Dependency(_))
    && previous.is_empty()
    && chdir.is_none()
    && typed.is_none()
    && !current.is_empty()
    && "host::".starts_with(current)
  {
    res
      .candidates
      .push(Candidate::new("host::", "Host runner qualifier"));
    res.nospace = true;
  }

  let Ok(runner) = resolve_completion_runner(chdir, selected) else {
    return res;
  };
  for prior in previous {
    let other = runner_prefix(prior);
    if other != selected
      && resolve_completion_runner(chdir, other).ok().as_ref() != Some(&runner)
    {
      return res;
    }
  }
  let qualifier = qualifier.map(|r| format!("{r}::")).unwrap_or_default();

  // Query only the selected space, and put the typed qualifier back once.
  let (space, prefix) = match local.split_once('/') {
    Some((s, rest)) if s.starts_with('@') => (&local[..s.len() + 1], rest),
    _ => ("", local),
  };
  let target = if space.is_empty() {
    None
  } else {
    if space == "@*/" && !selectors {
      return res;
    }
    let Ok(all) = format!("{space}**").parse::<Target>() else {
      return res;
    };
    Some(all)
  };
  let Some(list) = fetch_tasks(&runner, target).await else {
    return res;
  };
  let mut seen = HashSet::new();
  let mut offer = |value: &str, desc: &str| {
    if value.starts_with(prefix) && seen.insert(value.to_string()) {
      res
        .candidates
        .push(Candidate::new(format!("{qualifier}{space}{value}"), desc));
    }
  };
  let mut folders = BTreeSet::new();
  for task in &list.tasks {
    let Ok(key) = task.path.parse::<Target>().and_then(|t| t.key()) else {
      continue;
    };
    let path = key.path.as_str();
    offer(path, &crate::dekit::main::human_state(&task.state));
    if selectors {
      for (i, _) in path.match_indices('/') {
        folders.insert(path[..i].to_string());
      }
    }
  }
  if selectors {
    for folder in folders {
      offer(&format!("{folder}/**"), "folder tasks");
    }
    for tag in collect_tags(&list) {
      offer(&format!("+{tag}"), "tag");
    }
  }
  res
}

const BASH_SCRIPT: &str = r#"# Bash completion for dekit (dynamic)
# Add to ~/.bashrc: eval "$(dekit completions bash)"
_dekit_completions() {
  # Bash can split words at COMP_WORDBREAKS, so `host::web` and `--color=al`
  # arrive in pieces. Glue together the pieces with no blank between them
  # on the line. Bash passes the text Readline replaces as $2, even
  # when COMP_WORDS contains the whole word.
  local rest="${COMP_LINE:0:COMP_POINT}" trimmed w i n
  local -a words=()
  for (( i = 0; i <= COMP_CWORD; i++ )); do
    trimmed="${rest#"${rest%%[![:space:]]*}"}"
    w="${COMP_WORDS[i]}"
    if (( i == COMP_CWORD )); then
      w="$trimmed"
    fi
    n=${#words[@]}
    if (( n > 1 )) && [[ "$trimmed" == "$rest" ]]; then
      words[n-1]+="$w"
    else
      words+=("$w")
    fi
    rest="${trimmed#"$w"}"
  done
  local cur="$2"
  local word="${words[${#words[@]}-1]}"
  local pre="${word%"$cur"}"

  local line reply dirs=0 files=0 nospace=0 filenames=0
  local -a cands=()
  while IFS= read -r line; do
    case "$line" in
      ":dirs") dirs=1 ;;
      ":files") files=1 ;;
      ":nospace") nospace=1 ;;
      "") ;;
      *) cands+=("${line%%$'\t'*}") ;;
    esac
  done < <(dekit __complete $(( ${#words[@]} - 2 )) "${words[@]:1}" 2>/dev/null)

  if (( nospace )); then
    compopt -o nospace 2>/dev/null
  fi
  if (( dirs || files )) && compopt -o filenames 2>/dev/null; then
    filenames=1
  fi
  if (( dirs || files )); then
    local path="$word" option="" kind=-f
    if [[ "$word" == --*=* ]]; then
      path="${word#*=}"
      option="${word%"$path"}"
    fi
    if (( dirs )); then kind=-d; fi
    while IFS= read -r line; do cands+=("$option$line"); done \
      < <(compgen "$kind" -- "$path")
  fi

  # Both sources already filtered the raw prefix. A logs candidate can
  # also carry an inherited runner qualifier. Quote only the replacement.
  COMPREPLY=()
  for line in "${cands[@]}"; do
    reply="${line#"$pre"}"
    if (( !filenames )); then
      printf -v reply '%q' "$reply"
    fi
    COMPREPLY+=("$reply")
  done
}

complete -F _dekit_completions dekit
"#;

const ZSH_SCRIPT: &str = r#"#compdef dekit
# Zsh completion for dekit (dynamic)
# Add to ~/.zshrc: eval "$(dekit completions zsh)"
_dekit() {
  local -a words_in cands
  local line val desc dirs=0 files=0 nospace=0
  words_in=("${words[@]:1:$((CURRENT - 1))}")
  if (( ${#words_in[@]} == 0 )); then
    words_in=("")
  fi

  while IFS= read -r line; do
    case "$line" in
      ":dirs") dirs=1 ;;
      ":files") files=1 ;;
      ":nospace") nospace=1 ;;
      "") ;;
      *$'\t'*)
        val="${line%%$'\t'*}"
        desc="${line#*$'\t'}"
        cands+=("${val//:/\\:}:${desc}")
        ;;
      *)
        cands+=("${line//:/\\:}")
        ;;
    esac
  done < <(dekit __complete $(( ${#words_in[@]} - 1 )) "${words_in[@]}" 2>/dev/null)

  if (( ${#cands[@]} )); then
    # dekit already matched the prefix, before adding any inherited runner.
    if (( nospace )); then
      _describe -t dekit 'dekit' cands -U -S ''
    else
      _describe -t dekit 'dekit' cands -U
    fi
  fi
  if (( dirs || files )) && [[ "$PREFIX" == --*=* ]]; then
    compset -P 1 '*='
  fi
  if (( dirs )); then
    _files -/
  fi
  if (( files )); then
    _files
  fi
}

compdef _dekit dekit
"#;

const FISH_SCRIPT: &str = r#"# Fish completion for dekit (dynamic)
# Add to ~/.config/fish/completions/dekit.fish:
#   dekit completions fish > ~/.config/fish/completions/dekit.fish
function __dekit_complete
  set -l tokens (commandline -opc)
  set -l cur (commandline -ct)
  set -e tokens[1]
  for line in (dekit __complete (count $tokens) $tokens $cur 2>/dev/null)
    switch "$line"
      case ':dirs'
        __fish_complete_directories "$cur"
      case ':files'
        __fish_complete_path "$cur"
      case ':nospace'
      case '*'
        echo "$line"
    end
  end
end

complete -c dekit -f -a '(__dekit_complete)'
"#;

const POWERSHELL_SCRIPT: &str = r#"# PowerShell completion for dekit (dynamic)
# Add to $PROFILE: dekit completions powershell | Out-String | Invoke-Expression
Register-ArgumentCompleter -Native -CommandName dekit -ScriptBlock {
  param($wordToComplete, $commandAst, $cursorPosition)
  $tokens = @()
  $elements = $commandAst.CommandElements
  for ($i = 1; $i -lt $elements.Count; $i++) {
    if ($elements[$i].Extent.EndOffset -lt $cursorPosition) {
      if ($elements[$i] -is [System.Management.Automation.Language.StringConstantExpressionAst]) {
        $tokens += $elements[$i].Value
      } else {
        $tokens += $elements[$i].Extent.Text
      }
    }
  }
  $n = $tokens.Count
  $tokens += $wordToComplete
  $lines = & dekit __complete $n @tokens 2>$null
  foreach ($line in $lines) {
    if ($line -eq ':dirs' -or $line -eq ':files' -or $line -eq ':nospace' -or [string]::IsNullOrEmpty($line)) {
      continue
    }
    $parts = $line -split "`t", 2
    $val = $parts[0]
    $desc = if ($parts.Count -gt 1 -and $parts[1]) { $parts[1] } else { $val }
    $text = $val
    # A quoted tilde would be passed literally to the native command.
    if ($val -match '^(--chdir=)?~([\\/].*)?$') {
      $text = $Matches[1] + $HOME + $Matches[2]
    }
    if ($text -match '[^a-zA-Z0-9_./:\\+=-]') {
      $text = "'" + [System.Management.Automation.Language.CodeGeneration]::EscapeSingleQuotedStringContent($text) + "'"
    }
    [System.Management.Automation.CompletionResult]::new($text, $val, 'ParameterValue', $desc)
  }
}
"#;

#[cfg(test)]
mod tests {
  use super::*;

  fn words(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
  }

  #[cfg(unix)]
  #[test]
  fn bash_replaces_only_the_current_glob_or_option_value() {
    let Ok(shell) = which::which("bash") else {
      return;
    };
    let dir = crate::test_util::TempDir::new("bash-completion");
    std::fs::create_dir(dir.0.join("demo")).unwrap();
    let script = r#"
dekit() { printf 'host::services/**\tfolder tasks\n'; }
COMP_LINE='dekit stop host::services/'
COMP_POINT=${#COMP_LINE}
COMP_WORDS=(dekit stop host::services/)
COMP_CWORD=2
_dekit_completions dekit services/
printf '%s\n' "${COMPREPLY[0]}"

dekit() { echo :dirs; }
COMP_LINE='dekit ls --chdir=./de'
COMP_POINT=${#COMP_LINE}
COMP_WORDS=(dekit ls --chdir = ./de)
COMP_CWORD=4
_dekit_completions dekit ./de
printf '%s\n' "${COMPREPLY[0]}"
"#;
    let out = std::process::Command::new(shell)
      .current_dir(&dir.0)
      .arg("-c")
      .arg([BASH_SCRIPT, script].concat())
      .output()
      .unwrap();
    assert!(
      out.status.success(),
      "{}",
      String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"services/\\*\\*\n./demo\n");
  }

  #[test]
  fn powershell_quotes_project_paths_but_preserves_display_text() {
    let Ok(shell) = which::which("pwsh") else {
      return;
    };
    let script = r#"
function dekit { 'C:\Team''s $files & tools' }
$line = 'dekit -C '
$item = (TabExpansion2 $line $line.Length).CompletionMatches[0]
$item.CompletionText
$item.ListItemText
"#;
    let out = std::process::Command::new(shell)
      .args(["-NoProfile", "-NonInteractive", "-Command"])
      .arg([POWERSHELL_SCRIPT, script].concat())
      .output()
      .unwrap();
    assert!(
      out.status.success(),
      "{}",
      String::from_utf8_lossy(&out.stderr)
    );
    let result = String::from_utf8(out.stdout).unwrap();
    assert_eq!(
      result.lines().collect::<Vec<_>>(),
      [r"'C:\Team''s $files & tools'", r"C:\Team's $files & tools"]
    );
  }

  #[test]
  fn completion_words_restore_a_dropped_empty_word() {
    assert_eq!(
      completion_words(&words(&["1", "start"])),
      Some(words(&["start", ""]))
    );
    assert_eq!(
      completion_words(&words(&["1", "start", "we"])),
      Some(words(&["start", "we"]))
    );
    assert_eq!(completion_words(&words(&["0"])), Some(words(&[""])));
    assert_eq!(completion_words(&words(&["2", "start"])), None);
    assert_eq!(completion_words(&words(&["start"])), None);
  }

  #[tokio::test]
  async fn runner_completions_require_a_valid_unselected_runner() {
    let root = crate::dekit::main::cli();
    for args in [
      &["-C", ".", "up", "h"][..],
      &["runner", "upgrade", "--all", "h"],
      &["up", "de"],
    ] {
      let res = complete(&root, &words(args)).await;
      assert_eq!(res, CompletionResult::default(), "{args:?}");
    }
    for prefix in ["./de", "/tmp/", "~/dev/"] {
      let res = complete(&root, &words(&["up", prefix])).await;
      assert!(res.dirs, "{prefix}");
    }
  }

  #[tokio::test]
  async fn completes_top_level_subcommands_and_flags() {
    let root = crate::dekit::main::cli();
    let res = complete(&root, &words(&["re"])).await;
    let vals: Vec<&str> =
      res.candidates.iter().map(|c| c.value.as_str()).collect();
    assert!(vals.contains(&"restart"), "{vals:?}");
    assert!(vals.contains(&"reload"), "{vals:?}");

    let res = complete(&root, &words(&["--co"])).await;
    let vals: Vec<&str> =
      res.candidates.iter().map(|c| c.value.as_str()).collect();
    assert!(vals.contains(&"--color"), "{vals:?}");
  }

  #[tokio::test]
  async fn completes_nested_subcommands_and_enum_values() {
    let root = crate::dekit::main::cli();
    let res = complete(&root, &words(&["runner", "st"])).await;
    let vals: Vec<&str> =
      res.candidates.iter().map(|c| c.value.as_str()).collect();
    assert!(vals.contains(&"start"), "{vals:?}");
    assert!(vals.contains(&"stop"), "{vals:?}");
    assert!(vals.contains(&"status"), "{vals:?}");

    let res = complete(&root, &words(&["wait", "api", "--for", ""])).await;
    let vals: Vec<&str> =
      res.candidates.iter().map(|c| c.value.as_str()).collect();
    assert_eq!(vals, vec!["ready", "exit"]);

    let res = complete(&root, &words(&["ls", "--color=a"])).await;
    let vals: Vec<&str> =
      res.candidates.iter().map(|c| c.value.as_str()).collect();
    assert_eq!(vals, vec!["--color=auto", "--color=always"]);
  }

  #[tokio::test]
  async fn completes_help_topics_and_shells() {
    let root = crate::dekit::main::cli();
    let res = complete(&root, &words(&["help", "tar"])).await;
    let vals: Vec<&str> =
      res.candidates.iter().map(|c| c.value.as_str()).collect();
    assert!(vals.contains(&"targets"), "{vals:?}");

    let res = complete(&root, &words(&["help", "runner", "st"])).await;
    let vals: Vec<&str> =
      res.candidates.iter().map(|c| c.value.as_str()).collect();
    assert!(vals.contains(&"start"), "{vals:?}");
    assert!(vals.contains(&"stop"), "{vals:?}");
    assert!(vals.contains(&"status"), "{vals:?}");

    let res = complete(&root, &words(&["completions", ""])).await;
    let vals: Vec<&str> =
      res.candidates.iter().map(|c| c.value.as_str()).collect();
    assert_eq!(vals, vec!["bash", "zsh", "fish", "powershell"]);
  }

  #[tokio::test]
  async fn skips_used_non_repeatable_flags() {
    let root = crate::dekit::main::cli();
    let res = complete(&root, &words(&["--json", "logs", "--"])).await;
    let vals: Vec<&str> =
      res.candidates.iter().map(|c| c.value.as_str()).collect();
    assert!(!vals.contains(&"--json"), "{vals:?}");
    assert!(vals.contains(&"--follow"), "{vals:?}");
  }
}
