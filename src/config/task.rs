use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Result, bail};
use serde_yaml::Value;

use crate::cfg::{CfgCx, CfgNode, CfgObj, FromCfg};
use crate::kernel::task::RestartMode;
use crate::parse_shell::split_argv;
use crate::process::process_spec::{ProcessSpec, SessionToken};
use crate::spec::layer::Run;
use crate::spec::{Source, TaskLayer, TaskSpec};

/// A task entry of the config: its path, where it is written, and what
/// it says.
#[derive(Clone, Debug, PartialEq)]
pub struct ConfigTask {
  pub path: String,
  /// None for a task of mprocs.yaml: it is the runner's own.
  pub source: Option<Source>,
  pub layer: Arc<TaskLayer>,
}

impl ConfigTask {
  /// What a task made from it has, over `defaults`.
  pub fn flat(&self, defaults: &TaskLayer) -> TaskLayer {
    self.layer.on(defaults)
  }

  /// The entry with its deps where those tasks are here, as `placed` says.
  pub fn placed(&self, placed: &HashMap<String, String>) -> ConfigTask {
    ConfigTask {
      layer: Arc::new(self.layer.rename_deps(placed)),
      ..self.clone()
    }
  }

  /// Its deps, by path from the root.
  pub fn deps(&self) -> &[String] {
    self.layer.deps()
  }
}

/// Keys allowed under `defaults:` (shared process settings, no cmd/deps).
pub(crate) const TASK_SETTING_KEYS: &[&str] = &[
  "cwd",
  "env",
  "add_path",
  "pty",
  "user",
  "session",
  "autostart",
  "autorestart",
  "stop",
  "log",
  "scrollback_len",
  "mouse_scroll_speed",
];

/// Tag for tasks started on `dekit up` / at launch.
pub const AUTOSTART_TAG: &str = "autostart";

pub fn is_script(path: &Path) -> bool {
  matches!(
    path.extension().and_then(|ext| ext.to_str()),
    Some("js" | "mjs")
  )
}
/// Tag for tasks added at runtime rather than from config.
pub const DYNAMIC_TAG: &str = "dynamic";

/// `shell` keys, anywhere: dekit.yaml runs no shell.
pub(crate) const NO_SHELL: (&str, &str) = (
  "shell",
  "'shell' is not supported: 'cmd' runs a program without a shell; to use \
   a shell, run it in 'cmd', as in [\"bash\", \"-c\", \"...\"] or, on \
   Windows, [\"cmd\", \"/c\", \"...\"]",
);

/// Keys refused in a task and in `defaults`. `health` is kept for checks
/// on a running task, `restart` for how to restart one.
pub(crate) const REFUSED: &[(&str, &str)] = &[
  NO_SHELL,
  (
    "health",
    "'health' is not supported yet; 'ready' checks a starting task",
  ),
  (
    "restart",
    "'restart' would set how to restart a task and is not supported; to \
     restart after a failure, use 'autorestart: on-failure'",
  ),
];

/// Keys that were removed or are not supported, with what to write
/// instead.
pub(crate) fn refuse_removed(
  obj: &CfgObj<'_>,
  removed: &[(&str, &str)],
) -> Result<()> {
  for (key, message) in removed {
    if let Some(node) = obj.get(key) {
      bail!(node.error(message));
    }
  }
  Ok(())
}

impl FromCfg for SessionToken {
  fn from_cfg(node: &CfgNode<'_>, _cx: &CfgCx) -> Result<Self> {
    match node.raw().as_str().and_then(SessionToken::from_name) {
      Some(token) => Ok(token),
      None => bail!(node.error("expected user or admin")),
    }
  }
}

impl FromCfg for RestartMode {
  fn from_cfg(node: &CfgNode<'_>, _cx: &CfgCx) -> Result<Self> {
    if node.is_mapping() {
      bail!(
        node.error("the object form of 'autorestart' is not supported yet")
      );
    }
    match node.raw().as_str().and_then(RestartMode::from_name) {
      Some(restart) => Ok(restart),
      None => bail!(node.error("expected never, on-failure, or always")),
    }
  }
}

pub(crate) fn argv_from_cfg(node: &CfgNode<'_>) -> Result<Vec<String>> {
  argv_from_value(node.raw()).map_err(|err| node.error(err))
}

/// A `cmd` as written: an array is the argv as it is, a string is split
/// into one (`split_argv`).
fn argv_from_value(value: &Value) -> Result<Vec<String>, String> {
  let found = |value: &Value| match value {
    Value::Null => "null",
    Value::Bool(_) => "a boolean",
    Value::Number(_) => "a number",
    Value::String(_) => "a string",
    Value::Sequence(_) => "an array",
    Value::Mapping(_) => "an object",
    Value::Tagged(_) => "a tagged value",
  };
  match value {
    Value::String(line) => split_argv(line).map_err(|err| err.to_string()),
    Value::Sequence(items) if items.is_empty() => Err("cmd is empty".into()),
    Value::Sequence(items) => items
      .iter()
      .enumerate()
      .map(|(i, item)| match item {
        Value::String(arg) => Ok(arg.clone()),
        Value::Bool(_) | Value::Number(_) => Err(format!(
          "cmd[{i}] is {}, not a string; put it in quotes",
          found(item)
        )),
        other => Err(format!("cmd[{i}] is {}, not a string", found(other))),
      })
      .collect(),
    other => Err(format!(
      "expected a string or an array of strings, found {}",
      found(other)
    )),
  }
}

/// The spec a task runs as. `runner` is the identity script tasks
/// inherit; registration paths validate it exists before a script task
/// can reach here.
pub fn process_spec(
  spec: &TaskSpec,
  runner: Option<&crate::runner::RunnerSpec>,
) -> ProcessSpec {
  let mut cmd = match &spec.run {
    Run::Cmd(cmd) => ProcessSpec::from_argv(cmd.clone()),
    Run::Script(script) => {
      let runner = runner.expect("script tasks require a runner identity");
      // Runner identity travels in env, not argv, so the script sees
      // the same `[exe, script]` argv as `dekit script.js` on the CLI.
      let mut process = ProcessSpec::from_argv(vec![
        crate::binary::this()
          .expect("current executable is available")
          .path
          .to_string_lossy()
          .into_owned(),
        script.to_string_lossy().into_owned(),
      ]);
      process.env(
        crate::runner::ENV_RUNNER_ROOT,
        runner.root.to_str().expect("validated runner root"),
      );
      process.env(crate::runner::ENV_RUNNER_KIND, runner.kind.as_str());
      process
    }
  };

  for (k, v) in &spec.env {
    if let Some(v) = v {
      cmd.env(k, v);
    } else {
      cmd.env_remove(k);
    }
  }

  if !spec.add_path.is_empty() {
    // Base PATH is the task's own `env` override if it sets one, otherwise
    // the ambient PATH resolved at spawn time.
    let base = spec
      .env
      .get("PATH")
      .cloned()
      .flatten()
      .or_else(|| std::env::var("PATH").ok());
    let mut paths = spec.add_path.clone();
    if let Some(base) = base {
      paths.extend(std::env::split_paths(&base));
    }
    if let Ok(joined) = std::env::join_paths(&paths) {
      cmd.env("PATH", joined.to_string_lossy().into_owned());
    }
  }

  if let Some(cwd) = &spec.cwd {
    cmd.cwd(cwd.to_string_lossy());
  } else if let Ok(cwd) = std::env::current_dir() {
    cmd.cwd(cwd.to_string_lossy());
  }

  cmd.pty = spec.pty;
  cmd.user = spec.user.clone();
  cmd.session = spec.session;
  cmd
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::cfg::CfgDoc;
  use crate::kernel::task::TaskKind;
  use crate::spec::TaskLayer;
  use crate::spec::layer::Argv;
  use std::path::PathBuf;

  fn doc(yaml: &str) -> CfgDoc {
    CfgDoc::from_value(serde_yaml::from_str(yaml).unwrap())
  }

  fn parse(yaml: &str) -> Result<TaskLayer> {
    let cx = CfgCx::new(PathBuf::from("."));
    TaskLayer::read_entry(&doc(yaml).root(), &cx)
  }

  fn defaults(yaml: &str) -> Result<TaskLayer> {
    let cx = CfgCx::new(PathBuf::from("."));
    TaskLayer::read_defaults(&doc(yaml).root(), &cx)
  }

  fn spec(layer: &TaskLayer) -> TaskSpec {
    TaskSpec::resolve(layer).unwrap()
  }

  #[test]
  fn task_rejects_unknown_keys_with_suggestion() {
    let err = parse("cmd: [echo, hi]\nauto_restart: always\n")
      .err()
      .unwrap()
      .to_string();
    assert!(err.contains("unknown field 'auto_restart'"), "err={err}");
    assert!(err.contains("did you mean 'autorestart'?"), "err={err}");
  }

  #[test]
  fn pty_user_and_session_reach_the_process_spec() {
    let task =
      parse("cmd: [api]\npty: false\nuser: www\nsession: admin\n").unwrap();
    let process = process_spec(&spec(&task), None);
    assert!(!process.pty);
    assert_eq!(process.user.as_deref(), Some("www"));
    assert_eq!(process.session, Some(SessionToken::Admin));
    // Unset: a terminal, as the runner's user, on no desktop.
    let process = process_spec(&spec(&parse("cmd: [api]\n").unwrap()), None);
    assert!(process.pty);
    assert_eq!(process.user, None);
    assert_eq!(process.session, None);
  }

  #[test]
  fn session_takes_user_or_admin_and_user_a_name() {
    let err = parse("cmd: [api]\nsession: root\n").err().unwrap();
    assert!(err.to_string().contains("expected user or admin"), "{err}");
    let err = parse("cmd: [api]\nuser: ''\n").err().unwrap();
    assert!(err.to_string().contains("user is empty"), "{err}");
  }

  #[test]
  fn defaults_carry_pty_user_and_session() {
    let defaults = defaults("pty: false\nuser: www\nsession: user\n").unwrap();
    let task = spec(&parse("cmd: [api]\n").unwrap().over(&defaults));
    assert!(!task.pty);
    assert_eq!(task.user.as_deref(), Some("www"));
    assert_eq!(task.session, Some(SessionToken::User));
  }

  #[test]
  fn defaults_reject_cmd_key() {
    let err = defaults("cmd: [echo, nope]\ncwd: /tmp\n")
      .err()
      .unwrap()
      .to_string();
    assert!(err.contains("unknown field 'cmd'"), "err={err}");
  }

  #[test]
  fn defaults_take_no_ready_check() {
    for (yaml, expected) in [
      (
        "ready: {log: a}",
        "a ready check belongs to a task, not 'defaults' at <config>.ready",
      ),
      (
        "ready_log: a",
        "'ready_log' is now 'ready: {log: ...}', and a ready check belongs \
         to a task",
      ),
      ("restart: on-failure", "use 'autorestart: on-failure'"),
      ("shell: x", "'shell' is not supported"),
    ] {
      match defaults(yaml) {
        Ok(_) => panic!("{yaml}: accepted"),
        Err(err) => {
          let err = err.to_string();
          assert!(err.contains(expected), "{yaml}: {err}");
        }
      }
    }
  }

  /// The runner gives `dynamic` to its own tasks; written in the config
  /// it would be stripped, so it is refused instead.
  #[test]
  fn the_dynamic_tag_is_refused() {
    let err = match parse("cmd: x\ntags: [web, dynamic]") {
      Ok(_) => panic!("accepted"),
      Err(err) => err.to_string(),
    };
    assert!(err.contains("'dynamic' is the runner's tag"), "{err}");
    assert_eq!(spec(&parse("cmd: x\ntags: [web]").unwrap()).tags, ["web"]);
  }

  fn parse_err(yaml: &str) -> String {
    match parse(yaml) {
      Ok(_) => panic!("expected an error for {yaml}"),
      Err(err) => err.to_string(),
    }
  }

  #[test]
  fn ready_takes_one_check() {
    use crate::task::ready::{Probe, ReadyCheck};
    use std::time::Duration;

    let ready = |yaml: &str| spec(&parse(yaml).unwrap()).ready.unwrap();
    let task = ready("cmd: x\nready: {log: listening, timeout: 1m}");
    match task.check {
      ReadyCheck::Log(text) => assert_eq!(text, "listening"),
      other => panic!("{other:?}"),
    }
    assert_eq!(task.timeout, Some(Duration::from_secs(60)));

    match ready("cmd: x\nready: {tcp: 'db:5432'}").check {
      ReadyCheck::Probe {
        probe: Probe::Tcp { host, port },
        interval,
      } => {
        assert_eq!((host.as_deref(), port), (Some("db"), 5432));
        assert_eq!(interval, Duration::from_secs(1));
      }
      other => panic!("{other:?}"),
    }
    match ready("cmd: x\nready: {cmd: 'pg_isready -q', interval: 250ms}").check
    {
      ReadyCheck::Probe {
        probe: Probe::Cmd { argv },
        interval,
      } => {
        assert_eq!(argv, ["pg_isready", "-q"]);
        assert_eq!(interval, Duration::from_millis(250));
      }
      other => panic!("{other:?}"),
    }

    #[cfg(unix)]
    {
      let task = ready("cmd: x\nready: {sd_notify: true, timeout: 5s}");
      assert!(
        matches!(task.check, ReadyCheck::SdNotify),
        "{:?}",
        task.check
      );
      assert_eq!(task.timeout, Some(Duration::from_secs(5)));
    }

    for (yaml, expected) in [
      ("ready: listening", "expected an object"),
      ("ready: {}", "ready needs a check"),
      ("ready: {sd_notify: false}", "expected true"),
      ("ready: {sd_notify: 1}", "expected true"),
      (
        "ready: {sd_notify: true, interval: 1s}",
        "'interval' does not apply",
      ),
      ("ready: {log: a, tcp: 1}", "ready takes one check"),
      ("ready: {log: a, interval: 1s}", "'interval' does not apply"),
      ("ready: {http: 'https://x'}", "https is not supported"),
      ("ready: {tcp: 'db'}", "expected a port or host:port"),
      ("ready: {file: x, timeout: 10}", "expected a duration"),
      ("ready: {file: x, timeout: 0s}", "expected a duration"),
      ("ready: {log: a, retries: 3}", "unknown field 'retries'"),
      ("ready: {shell: 'curl x'}", "'shell' is not supported"),
    ] {
      let err = parse_err(&format!("cmd: x\n{yaml}"));
      assert!(err.contains(expected), "{yaml}: {err}");
    }
  }

  #[test]
  fn type_autorestart_and_reserved_keys() {
    let task =
      spec(&parse("cmd: x\ntype: job\nautorestart: on-failure").unwrap());
    assert_eq!(task.kind, TaskKind::Job);
    assert_eq!(task.autorestart, RestartMode::OnFailure);
    assert_eq!(
      spec(&parse("cmd: x\ntype: service").unwrap()).kind,
      TaskKind::Service
    );

    for (yaml, expected) in [
      ("type: job\nready: {log: a}", "a job takes no 'ready'"),
      (
        "type: job\nautorestart: always",
        "a job can't use 'autorestart: always'",
      ),
      ("type: batch", "unknown type 'batch'"),
      (
        "autorestart: sometimes",
        "expected never, on-failure, or always",
      ),
      ("autorestart: true", "expected never, on-failure, or always"),
      ("autorestart: {when: always}", "not supported yet"),
      (
        "restart: on-failure",
        "'restart' would set how to restart a task and is not supported; \
         to restart after a failure, use 'autorestart: on-failure'",
      ),
      (
        "health: {http: 'http://x'}",
        "'health' is not supported yet",
      ),
      ("ready_log: x", "'ready_log' is now 'ready: {log: ...}'"),
    ] {
      let err = parse_err(&format!("cmd: x\n{yaml}"));
      assert!(err.contains(expected), "{yaml}: {err}");
    }
  }

  #[test]
  fn cmd_is_an_argv_or_a_string() {
    let argv = |yaml: &str| match parse(yaml).unwrap().cmd {
      crate::spec::field::Field::Set(Argv(cmd)) => cmd,
      other => panic!("{yaml}: {other:?}"),
    };
    assert_eq!(
      argv("cmd: npm run 'my script'"),
      ["npm", "run", "my script"]
    );
    assert_eq!(
      argv("cmd: [npm, run, '*.js', 'a b']"),
      ["npm", "run", "*.js", "a b"]
    );
    // Windows paths, as the docs write them.
    assert_eq!(
      argv(r"cmd: server.exe --data 'C:\data'"),
      ["server.exe", "--data", r"C:\data"]
    );
    assert_eq!(
      argv(r"cmd: ['C:\tools\server.exe', --port, '80']"),
      [r"C:\tools\server.exe", "--port", "80"]
    );
    // An npm shim on Windows, as the docs write it.
    assert_eq!(
      argv(r#"cmd: ["cmd", "/c", "npm run dev"]"#),
      ["cmd", "/c", "npm run dev"]
    );
    for (yaml, expected) in [
      ("cmd: ''", "cmd string is empty at <config>.cmd"),
      ("cmd: []", "cmd is empty at <config>.cmd"),
      ("cmd: npm run *.js", "`*` needs quotes"),
      (
        "shell: npm start",
        "'shell' is not supported: 'cmd' runs a program",
      ),
      ("label: x", "task must define 'cmd' or 'script'"),
      (
        "cmd: [npm, run, 3000]",
        "cmd[2] is a number, not a string; put it in quotes at <config>.cmd",
      ),
      ("cmd: [npm, true]", "cmd[1] is a boolean"),
      ("cmd: [npm, null]", "cmd[1] is null, not a string at"),
      (
        "cmd: [npm, [run, dev]]",
        "cmd[1] is an array, not a string at",
      ),
      (
        "cmd: {npm: run}",
        "expected a string or an array of strings, found an object",
      ),
    ] {
      let err = parse_err(yaml);
      assert!(err.contains(expected), "{yaml}: {err}");
    }
  }

  #[test]
  fn stop_merges_key_by_key_over_defaults() {
    use crate::config::stop_signal::{Sig, StopSignal};
    use std::time::Duration;

    for (under, task) in [
      ("stop: SIGINT", "stop: {timeout: 60s}"),
      ("stop: {timeout: 60s}", "stop: SIGINT"),
      (
        "stop: {signal: SIGTERM, timeout: 5s}",
        "stop: {signal: SIGINT, timeout: 60s}",
      ),
    ] {
      let task = parse(&format!("cmd: x\n{task}")).unwrap();
      let task = spec(&task.over(&defaults(under).unwrap()));
      assert_eq!(
        task.stop,
        StopSignal::Signal {
          sig: Sig::Int,
          group: true,
        },
        "{under} + {task:?}"
      );
      assert_eq!(task.stop_timeout, Duration::from_secs(60));
    }
  }

  /// A null takes away what `defaults` gives, and so does an env
  /// variable's.
  #[test]
  fn a_null_clears_what_defaults_give() {
    let under =
      defaults("cwd: /d\nenv: {A: '1', B: '2'}\nautostart: true").unwrap();
    let task =
      parse("cmd: x\ncwd: null\nenv: {A: null}\nautostart: null").unwrap();
    let task = spec(&task.over(&under));
    assert_eq!(task.cwd, None);
    assert!(!task.autostart);
    assert_eq!(task.env.get("A"), Some(&None));
    assert_eq!(task.env.get("B"), Some(&Some("2".to_string())));
  }

  #[test]
  fn add_path_takes_priority_over_base_path() {
    let task =
      parse("cmd: ['true']\nenv: {PATH: /base/bin}\nadd_path: [/custom/bin]")
        .unwrap();
    let process = process_spec(&spec(&task), None);
    let path = process.env.get("PATH").cloned().flatten().unwrap();

    let custom = CfgCx::new(PathBuf::from("/")).resolve_path("/custom/bin");
    let expected = std::env::join_paths([custom, PathBuf::from("/base/bin")])
      .unwrap()
      .to_string_lossy()
      .into_owned();

    assert_eq!(path, expected);
  }
}
