//! A console in place of another, in the same process: the old one is
//! replaced by the dekit now at the path it was started from, which goes
//! on with what the old one showed. What that was travels in an
//! environment variable, so a dekit that does not know of it starts as
//! its command line says. Such a dekit also passes it on to what it
//! starts, so it names the process it is for, and any other ignores it.

use serde::{Deserialize, Serialize};

use crate::runner::RunnerSpec;

const ENV_REOPEN: &str = "DEKIT_REOPEN";

/// What a console goes on with.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Reopen {
  /// Without them a message is not one to go by.
  pub tabs: Vec<TabView>,
  /// The index of the one in focus.
  #[serde(default)]
  pub active: usize,
  #[serde(default)]
  pub toast: Option<String>,
}

/// What the variable holds.
#[derive(Deserialize, Serialize)]
struct Message<T> {
  /// The process it is for, which stays the same over an exec.
  pid: u32,
  #[serde(flatten)]
  reopen: T,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct TabView {
  /// It shows every running project, not one.
  #[serde(default)]
  pub all_projects: bool,
  /// None when no project is open in it.
  #[serde(default)]
  pub at: Option<Spot>,
}

/// Only what it takes to find the same row in a fresh list.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Spot {
  /// The project in focus, also of a tab that shows them all.
  pub runner: RunnerSpec,
  /// The path selected, as the runner has it.
  #[serde(default)]
  pub select: Option<String>,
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
    let json = r#"{
      "pid": 7, "new": 1, "tabs": [
        {"at": {"runner": {"kind": "project", "root": "/x"}, "new": 1}},
        {"all_projects": true, "new": 1}
      ]
    }"#;
    let read_in = read(json, 7).unwrap();
    assert_eq!((read_in.active, &read_in.toast), (0, &None));
    assert!(read_in.tabs[0].at.is_some() && !read_in.tabs[0].all_projects);
    assert!(read_in.tabs[1].at.is_none() && read_in.tabs[1].all_projects);
    assert_eq!(read(&read_in.message(7).unwrap(), 7), Some(read_in));
    // Nothing to go on with: the command line says what to open.
    assert_eq!(read(r#"{"pid": 7}"#, 7), None);
  }

  /// A dekit that did not know of it left it to its tasks.
  #[test]
  fn only_the_process_it_is_for_takes_it() {
    let json = r#"{"pid": 7, "tabs": []}"#;
    assert!(read(json, 7).is_some());
    assert_eq!(read(json, 8), None);
    assert_eq!(read(r#"{"tabs": []}"#, 7), None);
  }
}
