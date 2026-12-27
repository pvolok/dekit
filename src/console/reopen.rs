//! A console in place of another, in the same process: the old one is
//! replaced by the dekit now at the path it was started from, which goes
//! on with what the old one showed. What that was travels in an
//! environment variable, so a dekit that does not know of it starts as
//! its command line says. Such a dekit also passes it on to what it
//! starts, so it names the process it is for, and any other ignores it.

use serde::{Deserialize, Serialize};

use crate::runner::RunnerSpec;

const ENV_REOPEN: &str = "DEKIT_REOPEN";

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Reopen {
  /// The runner in focus.
  #[serde(flatten)]
  pub runner: RunnerSpec,
  #[serde(flatten)]
  pub view: View,
}

/// What the variable holds.
#[derive(Deserialize, Serialize)]
struct Message<T> {
  /// The process it is for, which stays the same over an exec.
  pid: u32,
  #[serde(flatten)]
  reopen: T,
}

/// What a console shows from its start.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct View {
  /// Every running project, not one.
  pub all_projects: bool,
  /// The path to select, as the runner has it.
  pub select: Option<String>,
  pub toast: Option<String>,
}

/// Takes what an earlier console left out of the environment, which the
/// runners and tasks started from here inherit.
///
/// # Safety
///
/// Nothing else may use the environment meanwhile: call it before the
/// process has a second thread.
pub unsafe fn take_from_env() -> Option<Reopen> {
  let value = std::env::var_os(ENV_REOPEN)?;
  unsafe { std::env::remove_var(ENV_REOPEN) };
  read(value.to_str()?, std::process::id())
}

fn read(value: &str, pid: u32) -> Option<Reopen> {
  let message: Message<Reopen> = serde_json::from_str(value).ok()?;
  (message.pid == pid).then_some(message.reopen)
}

impl Reopen {
  /// Replaces this process. Returns only if that failed.
  #[cfg(unix)]
  pub fn exec(&self) -> anyhow::Error {
    use crate::{binary, process::exec::exec};

    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let failed = binary::this().and_then(|this| {
      let message = self.message(std::process::id())?;
      Err(exec(&this.path, &args, &[(ENV_REOPEN, &message)]).into())
    });
    let Err(err): anyhow::Result<std::convert::Infallible> = failed;
    err.context("dekit is updated, but could not be opened again")
  }

  #[cfg(not(unix))]
  pub fn exec(&self) -> anyhow::Error {
    anyhow::anyhow!("dekit is updated; run it again")
  }

  #[cfg(any(unix, test))]
  fn message(&self, pid: u32) -> serde_json::Result<String> {
    serde_json::to_string(&Message { pid, reopen: self })
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Another dekit reads it: one may know more fields, or fewer.
  #[test]
  fn fields_can_be_missing_or_unknown() {
    let bare = read(r#"{"pid": 7, "kind": "project", "root": "/x"}"#, 7);
    let bare = bare.unwrap();
    assert_eq!(bare.view, View::default());
    let more =
      r#"{"pid": 7, "kind": "project", "root": "/x", "select": "a", "new": 1}"#;
    assert_eq!(read(more, 7).unwrap().view.select.as_deref(), Some("a"));
    assert_eq!(read(&bare.message(7).unwrap(), 7), Some(bare));
  }

  /// A dekit that did not know of it left it to its tasks.
  #[test]
  fn only_the_process_it_is_for_takes_it() {
    let json = r#"{"pid": 7, "kind": "project", "root": "/x"}"#;
    assert!(read(json, 7).is_some());
    assert_eq!(read(json, 8), None);
    assert_eq!(read(r#"{"kind": "project", "root": "/x"}"#, 7), None);
  }
}
