use anyhow::Result;

use crate::cfg::CfgNode;
pub use crate::task::process_task::{Sig, StopSignal};

/// Keys of a task's `stop` object.
pub(crate) const STOP_KEYS: &[&str] =
  &["signal", "group", "keys", "cmd", "timeout"];

pub(crate) fn sig_from_cfg(node: &CfgNode<'_>) -> Result<Sig> {
  let name = node.as_str()?;
  Sig::from_name(name).ok_or_else(|| {
    node.error(format!(
      "unknown signal '{name}'; expected a signal name such as SIGINT or SIGTERM"
    ))
  })
}

#[cfg(test)]
mod tests {
  use std::path::PathBuf;
  use std::time::Duration;

  use super::*;
  use crate::cfg::{CfgCx, CfgDoc};
  use crate::spec::field::{Field, Part};
  use crate::spec::layer::StopLayer;
  use crate::term::key::{Key, KeyCode, KeyMods, MediaKeyCode};

  fn parse(yaml: &str) -> Result<StopLayer> {
    let value: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
    let cx = CfgCx::new(PathBuf::from("."));
    let doc = CfgDoc::from_value(value);
    StopLayer::read(&doc.root(), &cx)
  }

  fn stop(yaml: &str) -> StopSignal {
    parse(yaml).unwrap().signal.value().cloned().unwrap()
  }

  #[test]
  fn signal_name_targets_the_group() {
    match stop("SIGINT") {
      StopSignal::Signal {
        sig: Sig::Int,
        group: true,
      } => (),
      other => panic!("{other:?}"),
    }
    // Any standard signal, not just INT/TERM/KILL.
    match stop("SIGHUP") {
      StopSignal::Signal {
        sig: Sig::Hup,
        group: true,
      } => (),
      other => panic!("{other:?}"),
    }
    match stop("{signal: SIGKILL, group: false}") {
      StopSignal::Signal {
        sig: Sig::Kill,
        group: false,
      } => (),
      other => panic!("{other:?}"),
    }
    assert_eq!(parse("SIGINT").unwrap().timeout, Field::Inherit);
  }

  #[test]
  fn object_forms() {
    match stop("{keys: ['<C-a>', '<F13>', '<MediaPlayPause>']}") {
      StopSignal::Keys(keys) => assert_eq!(
        keys,
        [
          Key::new(KeyCode::Char('a'), KeyMods::CONTROL),
          Key::new(KeyCode::F(13), KeyMods::NONE),
          Key::new(KeyCode::Media(MediaKeyCode::PlayPause), KeyMods::NONE),
        ]
      ),
      other => panic!("{other:?}"),
    }
    match stop("{cmd: 'docker compose stop'}") {
      StopSignal::Cmd(argv) => assert_eq!(argv, ["docker", "compose", "stop"]),
      other => panic!("{other:?}"),
    }
    match stop("{cmd: \"kill -INT '1 2'\"}") {
      StopSignal::Cmd(argv) => assert_eq!(argv, ["kill", "-INT", "1 2"]),
      other => panic!("{other:?}"),
    }
    match stop("{cmd: [kill, -INT, '1 2']}") {
      StopSignal::Cmd(argv) => assert_eq!(argv, ["kill", "-INT", "1 2"]),
      other => panic!("{other:?}"),
    }
    // Only a timeout: the signal comes from `defaults`.
    let config = parse("{timeout: 30s}").unwrap();
    assert!(config.signal.is_inherit(), "{config:?}");
    assert_eq!(config.timeout, Field::Set(Duration::from_secs(30)));
  }

  #[test]
  fn bad_forms() {
    for (yaml, expected) in [
      ("shutdown", "unknown signal 'shutdown'"),
      ("kill", "unknown signal 'kill'"),
      ("{signal: TERM}", "unknown signal 'TERM'"),
      ("{cmd: x, keys: []}", "stop takes at most one of"),
      ("{signal: SIGINT, cmd: x}", "stop takes at most one of"),
      ("{shell: x}", "'shell' is not supported"),
      ("{cmd: x, group: true}", "'group' goes with 'signal'"),
      ("{group: false}", "'group' goes with 'signal'"),
      ("{send-keys: ['<C-c>']}", "'send-keys' is now 'keys'"),
      ("{keys: ['.exit']}", "Expected \"<\""),
      ("{cmd: x, timeout: 5}", "expected a duration"),
    ] {
      let err = match parse(yaml) {
        Ok(config) => panic!("{yaml}: accepted {config:?}"),
        Err(err) => err.to_string(),
      };
      assert!(err.contains(expected), "{yaml}: {err}");
    }
  }
}
