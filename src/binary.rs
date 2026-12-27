//! The dekit binary a process was started from. An update, or a build,
//! puts another file at its path while the process goes on with the old
//! one; the file's size and time, taken as the process starts, tell the
//! two apart where their versions are the same.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::{Duration, UNIX_EPOCH};

use anyhow::Context;
use serde::{Deserialize, Serialize};

const VERSION_TIMEOUT: Duration = Duration::from_secs(20);

/// Which build a file holds, as far as the file itself says. Not its
/// inode: `cargo build` with nothing to do puts a copy in its place, with
/// the time the first one had.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FileStamp {
  pub size: u64,
  /// When it was written, in milliseconds since the epoch.
  pub modified_ms: u64,
}

impl FileStamp {
  fn of(path: &Path) -> std::io::Result<Self> {
    let meta = std::fs::metadata(path)?;
    let modified = meta.modified()?.duration_since(UNIX_EPOCH);
    Ok(FileStamp {
      size: meta.len(),
      modified_ms: modified.unwrap_or_default().as_millis() as u64,
    })
  }
}

/// The dekit a file holds.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Build {
  pub version: String,
  pub stamp: FileStamp,
}

/// A binary, and what was at its path when this was taken.
#[derive(Clone, Debug)]
pub struct Binary {
  /// Canonical.
  pub path: PathBuf,
  pub build: Build,
}

/// The binary this process was started from. Taken once, as the process
/// starts: once the file is replaced its stamp is another build's, and
/// Linux names no path for it.
pub fn this() -> anyhow::Result<&'static Binary> {
  static THIS: OnceLock<Result<Binary, String>> = OnceLock::new();
  let this = THIS.get_or_init(|| {
    let read = || -> anyhow::Result<Binary> {
      let path = dunce::canonicalize(std::env::current_exe()?)?;
      let build = Build {
        version: env!("CARGO_PKG_VERSION").to_string(),
        stamp: FileStamp::of(&path)?,
      };
      Ok(Binary { path, build })
    };
    read().map_err(|err| format!("{err:#}"))
  });
  this
    .as_ref()
    .map_err(|err| anyhow::anyhow!("cannot find this dekit's binary: {err}"))
}

/// Reads what the file at `path` holds now, which has it say its version:
/// a binary that does not run here is an error.
pub async fn on_disk(path: &Path) -> anyhow::Result<Build> {
  let shown = path.display();
  let stamp =
    FileStamp::of(path).with_context(|| format!("cannot read {shown}"))?;
  if let Ok(this) = this()
    && this.path == path
    && this.build.stamp == stamp
  {
    return Ok(this.build.clone());
  }
  let output = tokio::process::Command::new(path)
    .arg("--version")
    .stdin(Stdio::null())
    .kill_on_drop(true)
    .output();
  let output = tokio::time::timeout(VERSION_TIMEOUT, output)
    .await
    .map_err(|_| anyhow::anyhow!("{shown} does not answer"))?
    .with_context(|| format!("cannot run {shown}"))?;
  let said = String::from_utf8_lossy(&output.stdout);
  match said.trim().strip_prefix("dekit ") {
    Some(version) if output.status.success() => Ok(Build {
      version: version.to_string(),
      stamp,
    }),
    _ => anyhow::bail!("{shown} does not run as dekit"),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::test_util::TempDir;

  #[test]
  fn a_copy_that_keeps_the_time_is_the_same_build() {
    let dir = TempDir::new("stamp");
    let (first, copy) = (dir.0.join("first"), dir.0.join("copy"));
    std::fs::write(&first, "one").unwrap();
    std::fs::write(&copy, "one").unwrap();
    let time = std::fs::metadata(&first).unwrap().modified().unwrap();
    let file = std::fs::File::options().write(true).open(&copy).unwrap();
    file.set_modified(time).unwrap();
    let stamp = FileStamp::of(&first).unwrap();
    assert_eq!(FileStamp::of(&copy).unwrap(), stamp);
    file.set_modified(time + Duration::from_millis(5)).unwrap();
    assert_ne!(FileStamp::of(&copy).unwrap(), stamp);
  }
}
