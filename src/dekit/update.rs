//! Updating dekit: installing a new one, and moving the runners to it.
//! `dekit update` and the console's update dialog are made of the same
//! steps.
//!
//! Every process follows the file it was started from: it is behind once
//! another dekit is at that path, whoever put it there. An update puts a
//! release there, by running the install script again into the directory
//! of this binary; only a dekit the script installed updates itself, and
//! the script leaves a receipt with its path.
//!
//! Released binaries keep calling `INSTALL_URL` with `DEKIT_INSTALL_DIR`
//! and `DEKIT_VERSION`, and reading the receipt. Of the dekit they find
//! at a path, which can be any later one, they run `--version`,
//! `runner upgrade --all`, and `down` and `up` with `-C <root>` or `host`,
//! reading why one failed after `error: `; and a console leaves
//! `DEKIT_REOPEN` for it. None of these may change meaning.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, bail};
use futures::future::join_all;
use tokio::process::Command;

use crate::binary::{self, Binary, Build};
use crate::dekit::{output::Output, rpc_client::rpc_request};
use crate::protocol::{RpcRequest, rpc::UpgradeResult};
use crate::runner::{
  RunnerKind, RunnerSpec,
  lockfile::{self, RunnerRecord, RunnerState},
  projects::basename,
  user_data_dir,
};

const INSTALL_URL: &str = if cfg!(windows) {
  "https://dekit.run/install.ps1"
} else {
  "https://dekit.run/install.sh"
};
/// The install script's own default for `DEKIT_RELEASES_URL`.
const RELEASES_URL: &str = "https://github.com/pvolok/dekit/releases";

/// `dekit update`: installs a release, then has it switch the runners.
pub async fn update(version: Option<&str>, out: &Output) -> anyhow::Result<()> {
  let exe = &binary::this()?.path;
  if !installed_by_script(exe) {
    bail!(
      "this dekit was not installed by the install script (https://dekit.run); update it the way you installed it, then run `dekit runner upgrade --all`"
    );
  }
  // With --json, stdout carries only the runners' results.
  let stdout = if out.json {
    Stdio::from(std::io::stderr())
  } else {
    Stdio::inherit()
  };
  let version = version.unwrap_or("latest");
  run_installer(exe, version, stdout, Stdio::inherit()).await?;

  let mut upgrade = std::process::Command::new(exe);
  upgrade.args(["runner", "upgrade", "--all"]);
  if out.json {
    upgrade.arg("--json");
  }
  // The installed dekit may predate `--color`.
  out.color_mode.pass_to(&mut upgrade);
  let status = upgrade
    .status()
    .with_context(|| format!("cannot run {}", exe.display()))?;
  if !status.success() {
    std::process::exit(status.code().unwrap_or(1));
  }
  Ok(())
}

/// `dekit runner upgrade --all`: switches every running runner that is
/// behind the file it was started from.
pub async fn upgrade_all(out: &Output) -> anyhow::Result<()> {
  let mut results = Vec::new();
  let mut failed = false;
  for found in find_runners().await? {
    let (root, was) = (found.runner.root.display(), &found.version);
    let mut version = was.clone();
    let mut error = None;
    let (result, note) = match &found.next {
      // Its file is gone, or in the middle of a build: not for this
      // command to replace.
      Err(err) => {
        error = Some(err.clone());
        ("kept", format!("Kept {root} on dekit {was}: {err}"))
      }
      Ok(None) => ("current", format!("{root} already runs dekit {was}.")),
      Ok(Some(_)) if cfg!(windows) => (
        "restart_needed",
        format!(
          "{root} runs dekit {was} until its runner restarts (`dekit down`, then `dekit up`)."
        ),
      ),
      Ok(Some(_)) => match switch_runner(&found.runner, &found.binary).await {
        Ok(upgraded) => {
          version = upgraded.version;
          let to = match version == *was {
            true => "to the new build of it".to_string(),
            false => format!("to {version}"),
          };
          (
            "upgraded",
            format!("Upgraded {root} from dekit {was} {to}."),
          )
        }
        Err(err) => {
          error = Some(format!("{err:#}"));
          ("failed", format!("Could not upgrade {root}: {err:#}"))
        }
      },
    };
    if result == "failed" {
      failed = true;
      if !out.json {
        out.error(&note);
      }
    } else if !out.json {
      let styled = match result {
        "upgraded" => out.stdout.green(&note),
        "restart_needed" | "kept" => out.stdout.yellow(&note),
        _ => out.stdout.dim(&note),
      };
      out.writeln_stdout(&styled)?;
    }
    results.push(serde_json::json!({
      "kind": found.runner.kind,
      "root": found.runner.root,
      "result": result,
      "version": version,
      "error": error,
    }));
  }
  if out.json {
    out.emit_json(&results)?;
  } else if results.is_empty() {
    out.writeln_stdout(&out.stdout.dim("No runners are running."))?;
  }
  if failed {
    bail!("could not upgrade every runner");
  }
  Ok(())
}

/// What there is to update.
pub struct Found {
  pub client: FoundClient,
  pub runners: Vec<FoundRunner>,
}

/// This process's own dekit.
pub struct FoundClient {
  pub binary: PathBuf,
  pub version: String,
  /// The dekit at its path, none when that is what it runs; or why it
  /// can't be told.
  pub next: Result<Option<Build>, String>,
  pub release: Release,
}

/// A release later than the dekit at the client's path.
pub enum Release {
  /// There is none, or no telling how to install it.
  Current,
  /// One the install script can put there.
  Install(String),
  /// One a package manager installs, with the command that does.
  Manual {
    version: String,
    command: &'static str,
    /// To another path, where what runs now does not see it.
    moves: bool,
  },
  /// Why it could not be looked up.
  Unknown(String),
}

pub async fn find() -> anyhow::Result<Found> {
  let this = binary::this()?;
  let records = running().await?;
  let files = files(&records).chain([this.path.clone()]);
  let (held, latest) = tokio::join!(held(files), latest(&this.path));
  Ok(Found {
    client: found_client(this, held[&this.path].clone(), latest),
    runners: found_runners(records, &held),
  })
}

/// The latest release and how to install it, or why it could not be
/// looked up; none for a build, which a release is not to replace.
async fn latest(exe: &Path) -> Option<(InstalledBy, anyhow::Result<String>)> {
  let by = installed_by(exe)?;
  Some((by, latest_release().await))
}

fn found_client(
  this: &Binary,
  held: Result<Build, String>,
  latest: Option<(InstalledBy, anyhow::Result<String>)>,
) -> FoundClient {
  let there = &held.as_ref().unwrap_or(&this.build).version;
  let release = match latest {
    None => Release::Current,
    Some((_, Err(err))) => Release::Unknown(format!("{err:#}")),
    Some((_, Ok(latest))) if !is_later(&latest, there) => Release::Current,
    Some((InstalledBy::Script, Ok(version))) => Release::Install(version),
    Some((InstalledBy::Manager { command, moves }, Ok(version))) => {
      Release::Manual {
        version,
        command,
        moves,
      }
    }
  };
  FoundClient {
    binary: this.path.clone(),
    version: this.build.version.clone(),
    next: held.map(|held| (held != this.build).then_some(held)),
    release,
  }
}

/// A running runner, and what it would switch to.
pub struct FoundRunner {
  pub runner: RunnerSpec,
  pub version: String,
  /// What it follows: the file it was started from.
  pub binary: PathBuf,
  /// The dekit there, none when the runner runs it already; or why that
  /// can't be told.
  pub next: Result<Option<Build>, String>,
}

async fn find_runners() -> anyhow::Result<Vec<FoundRunner>> {
  let records = running().await?;
  let held = held(files(&records)).await;
  Ok(found_runners(records, &held))
}

fn found_runners(records: Vec<RunnerRecord>, held: &Held) -> Vec<FoundRunner> {
  let found = records.into_iter().map(|record| {
    let binary = PathBuf::from(&record.binary);
    let next = held[&binary].clone();
    FoundRunner {
      runner: record.spec(),
      next: next.map(|held| (!record.runs(&held)).then_some(held)),
      version: record.version,
      binary,
    }
  });
  found.collect()
}

/// The running runners, by name.
async fn running() -> anyhow::Result<Vec<RunnerRecord>> {
  let records = tokio::task::spawn_blocking(lockfile::list_runners).await??;
  let records = records.into_iter().filter(|info| info.is_running);
  let mut records: Vec<_> = records.map(|info| info.contents).collect();
  records.sort_by_cached_key(|record| {
    let name = basename(Path::new(&record.root)).to_lowercase();
    (name, record.root.clone())
  });
  Ok(records)
}

fn files(records: &[RunnerRecord]) -> impl Iterator<Item = PathBuf> {
  records.iter().map(|record| PathBuf::from(&record.binary))
}

/// What files hold, or why that can't be told.
type Held = HashMap<PathBuf, Result<Build, String>>;

/// Asks each file once, however many follow it.
async fn held(files: impl Iterator<Item = PathBuf>) -> Held {
  let files: HashSet<PathBuf> = files.collect();
  let held = join_all(files.into_iter().map(|file| async move {
    let held = binary::on_disk(&file).await;
    (file, held.map_err(|err| format!("{err:#}")))
  }));
  held.await.into_iter().collect()
}

/// Replaces the runner live with `binary`; the reply comes from the new
/// image. A resume that fails after the switch records why, then exits.
pub async fn switch_runner(
  runner: &RunnerSpec,
  binary: &Path,
) -> anyhow::Result<UpgradeResult> {
  let request = RpcRequest::Upgrade {
    binary: binary.to_string_lossy().into_owned(),
  };
  match rpc_request(runner, request, false).await {
    Ok(result) => Ok(serde_json::from_value(result)?),
    Err(err) => match lockfile::get_runner_state(runner)? {
      RunnerState::Failed(error) => bail!("{error}"),
      RunnerState::Absent
      | RunnerState::Starting
      | RunnerState::Ready(_)
      | RunnerState::Stale(_) => Err(err),
    },
  }
}

/// Stops the runner, if it is running, and starts it with `binary`, for
/// one that can't switch live: its tasks start over.
pub async fn restart_runner(
  runner: &RunnerSpec,
  binary: &Path,
) -> anyhow::Result<()> {
  stop_runner(runner, binary).await?;
  run_on("up", runner, binary).await
}

/// Stops the runner, for one that can't be started again either.
pub async fn stop_runner(
  runner: &RunnerSpec,
  binary: &Path,
) -> anyhow::Result<()> {
  run_on("down", runner, binary).await
}

async fn run_on(
  verb: &str,
  runner: &RunnerSpec,
  binary: &Path,
) -> anyhow::Result<()> {
  let mut command = Command::new(binary);
  match runner.kind {
    RunnerKind::Host => command.args([verb, "host"]),
    // Not as a reference, which not every path can be.
    RunnerKind::Project => command.arg("-C").arg(&runner.root).arg(verb),
  };
  let output = command
    .stdin(Stdio::null())
    .output()
    .await
    .with_context(|| format!("cannot run {}", binary.display()))?;
  if !output.status.success() {
    bail!("`dekit {verb}` failed: {}", why(&output.stderr));
  }
  Ok(())
}

/// How this dekit was installed, and so how a new one is.
enum InstalledBy {
  /// The install script: it can run again.
  Script,
  /// A package manager, which the user runs, and whether it has each
  /// version at a path of its own.
  Manager { command: &'static str, moves: bool },
}

/// None for a dekit that was built, or put there in a way that does not
/// show.
fn installed_by(exe: &Path) -> Option<InstalledBy> {
  let within = |dir: &str| exe.components().any(|part| part.as_os_str() == dir);
  // Only npm keeps its global packages apart from any `package.json`.
  let global = within("global");
  let moves = within(".pnpm");
  let command = if installed_by_script(exe) {
    return Some(InstalledBy::Script);
  } else if within("node_modules") {
    if moves && global {
      "pnpm add -g @dekit/cli@latest"
    } else if moves {
      "pnpm update --latest @dekit/cli"
    } else if global && within(".bun") {
      "bun add -g @dekit/cli@latest"
    } else if global && within("yarn") {
      "yarn global add @dekit/cli@latest"
    } else if in_project(exe) {
      "npm install @dekit/cli@latest"
    } else {
      "npm install -g @dekit/cli@latest"
    }
  } else if within(".cargo") {
    "cargo install dekit"
  } else if in_python(exe) {
    if within("uv") {
      "uv tool upgrade dekit-cli"
    } else if within("pipx") {
      "pipx upgrade dekit-cli"
    } else {
      "pip install -U dekit-cli"
    }
  } else {
    return None;
  };
  Some(InstalledBy::Manager { command, moves })
}

/// Whether the `node_modules` that `exe` is in is a project's own, not
/// the global one.
fn in_project(exe: &Path) -> bool {
  let modules = exe.ancestors().filter(|dir| dir.ends_with("node_modules"));
  let holder = modules.last().and_then(Path::parent);
  holder.is_some_and(|dir| dir.join("package.json").is_file())
}

/// Whether the Python environment whose scripts `exe` is among has the
/// package it comes in.
fn in_python(exe: &Path) -> bool {
  let Some(prefix) = exe.parent().and_then(Path::parent) else {
    return false;
  };
  let entries = |dir: PathBuf| std::fs::read_dir(dir).into_iter().flatten();
  let lib = prefix.join("lib");
  let versions = entries(lib.clone())
    .flatten()
    .filter(|entry| entry.file_name().to_string_lossy().starts_with("python"));
  // Windows has the packages right under it.
  let libs = std::iter::once(lib).chain(versions.map(|entry| entry.path()));
  libs
    .flat_map(|lib| ["site-packages", "dist-packages"].map(|dir| lib.join(dir)))
    .flat_map(entries)
    .flatten()
    .any(|entry| {
      let name = entry.file_name();
      let name = name.to_string_lossy();
      name.starts_with("dekit_cli-") && name.ends_with(".dist-info")
    })
}

/// The receipt holds the path of the binary the script installed last.
fn installed_by_script(exe: &Path) -> bool {
  let Ok(dir) = user_data_dir() else {
    return false;
  };
  let Ok(path) = std::fs::read_to_string(dir.join("install")) else {
    return false;
  };
  dunce::canonicalize(path.trim_end()).is_ok_and(|path| path == exe)
}

/// The version of the latest release: `<releases>/latest` redirects to
/// its page.
async fn latest_release() -> anyhow::Result<String> {
  let releases = std::env::var("DEKIT_RELEASES_URL")
    .unwrap_or_else(|_| RELEASES_URL.to_string());
  let url = format!("{releases}/latest");
  // Both print the headers of each answer, curl on stdout and wget on
  // stderr, and both can end with an error over the page itself.
  let output = fetch(
    &["-sSI", "--max-time", "10", &url],
    &["-S", "--spider", "-T", "10", &url],
  )
  .await?;
  let said = [&output.stdout[..], &output.stderr[..]].concat();
  released_version(&String::from_utf8_lossy(&said))
    .with_context(|| format!("no release found at {url}"))
}

/// The version in the last `Location: …/tag/v1.2.3` of the headers.
fn released_version(headers: &str) -> Option<String> {
  headers.lines().rev().find_map(|line| {
    let (name, value) = line.trim().split_once(':')?;
    let (_, tag) = value.trim().rsplit_once("/tag/v")?;
    let version = tag.split_whitespace().next()?;
    let is_location = name.eq_ignore_ascii_case("location");
    is_location.then(|| version.to_string())
  })
}

/// Whether `release`, which is no prerelease, is later than `version`.
fn is_later(release: &str, version: &str) -> bool {
  let numbers = |version: &str| -> Option<Vec<u64>> {
    version.split('.').map(|part| part.parse().ok()).collect()
  };
  let (core, is_pre) = match version.split_once('-') {
    Some((core, _)) => (core, true),
    None => (version, false),
  };
  match (numbers(release), numbers(core)) {
    (Some(release), Some(core)) => release > core || is_pre && release == core,
    _ => false,
  }
}

/// Installs a release over this dekit, quietly, and reads what is there
/// then.
pub async fn install(version: &str) -> anyhow::Result<Build> {
  let exe = &binary::this()?.path;
  run_installer(exe, version, Stdio::null(), Stdio::piped()).await?;
  binary::on_disk(exe).await
}

async fn run_installer(
  exe: &Path,
  version: &str,
  stdout: Stdio,
  stderr: Stdio,
) -> anyhow::Result<()> {
  let dir = exe.parent().context("the dekit binary has no directory")?;
  let url = std::env::var("DEKIT_INSTALL_URL")
    .unwrap_or_else(|_| INSTALL_URL.to_string());

  #[cfg(unix)]
  let mut installer = {
    let mut installer = Command::new("sh");
    installer.arg("-s").stdin(Stdio::piped());
    installer
  };
  #[cfg(windows)]
  let mut installer = {
    let mut installer = Command::new("powershell");
    installer.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command"]);
    installer.arg("irm $env:DEKIT_INSTALL_URL | iex");
    installer.env("DEKIT_INSTALL_URL", &url);
    // PowerShell 7's module path breaks Windows PowerShell's own modules
    // (Get-FileHash, Expand-Archive); without it, powershell uses its default.
    installer.env_remove("PSModulePath");
    installer.stdin(Stdio::null());
    installer
  };
  installer
    .env("DEKIT_INSTALL_DIR", dir)
    .env("DEKIT_VERSION", version)
    .stdout(stdout)
    .stderr(stderr);

  #[cfg(unix)]
  let output = {
    use tokio::io::AsyncWriteExt;

    let script = download(&url).await?;
    let mut child = installer.spawn().context("cannot run sh")?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    // An installer that stops reading has failed; its status says so.
    let written = stdin.write_all(&script).await;
    drop(stdin);
    let output = child.wait_with_output().await?;
    if output.status.success() {
      written?;
    }
    output
  };
  #[cfg(windows)]
  let output = {
    let child = installer.spawn().context("cannot run powershell")?;
    child.wait_with_output().await?
  };

  if !output.status.success() {
    // Nothing captured was shown as it came.
    match why(&output.stderr) {
      why if why.is_empty() => {
        bail!("the installer failed; dekit was not updated")
      }
      why => bail!("the installer failed: {why}"),
    }
  }
  Ok(())
}

#[cfg(unix)]
async fn download(url: &str) -> anyhow::Result<Vec<u8>> {
  let output = fetch(&["-fsSL", url], &["-qO-", url]).await?;
  if !output.status.success() || output.stdout.is_empty() {
    bail!("could not download {url}: {}", why(&output.stderr));
  }
  Ok(output.stdout)
}

/// Runs curl, or wget where there is no curl.
async fn fetch(
  curl: &[&str],
  wget: &[&str],
) -> anyhow::Result<std::process::Output> {
  for (program, args) in [("curl", curl), ("wget", wget)] {
    let output = Command::new(program)
      .args(args)
      .stdin(Stdio::null())
      .kill_on_drop(true)
      .output();
    match output.await {
      Ok(output) => return Ok(output),
      Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
      Err(err) => {
        return Err(err).with_context(|| format!("cannot run {program}"));
      }
    }
  }
  bail!("curl or wget is needed to download dekit")
}

/// Why a program failed, by what it printed: dekit's `error:`, which
/// hints can follow, or else the last line.
fn why(stderr: &[u8]) -> String {
  let said = String::from_utf8_lossy(stderr);
  let mut lines = said.lines().map(str::trim).rev();
  let error = lines.clone().find_map(|line| line.strip_prefix("error: "));
  let last = || lines.find(|line| !line.is_empty()).unwrap_or_default();
  let line = error.unwrap_or_else(last);
  line.strip_prefix("dekit: ").unwrap_or(line).to_string()
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::test_util::TempDir;

  #[test]
  fn the_latest_release_is_where_the_page_redirects() {
    let curl = "HTTP/2 302 \r\nserver: x\r\n\
      location: https://github.com/pvolok/dekit/releases/tag/v0.13.0\r\n\r\n";
    assert_eq!(released_version(curl).unwrap(), "0.13.0");
    let wget = "  HTTP/1.1 302 Found\n  \
      Location: https://github.com/pvolok/dekit/releases/tag/v1.2.3\n\
      Location: https://x/releases/tag/v1.2.3 [following]\n  HTTP/1.1 200 OK\n";
    assert_eq!(released_version(wget).unwrap(), "1.2.3");
    assert_eq!(released_version("HTTP/2 200\r\nserver: x\r\n"), None);
  }

  #[test]
  fn a_package_manager_shows_in_the_path_or_beside_it() {
    let temp = TempDir::new("by");
    let dir = &temp.0;
    let command = |exe: &str| match installed_by(&dir.join(exe)) {
      Some(InstalledBy::Manager { command, .. }) => command,
      _ => "",
    };
    for env in ["env", "uv/tools/dekit-cli"] {
      let packages = dir.join(env).join("lib/python3.13/site-packages");
      std::fs::create_dir_all(packages.join("dekit_cli-0.12.1.dist-info"))
        .unwrap();
    }
    let npm = "lib/node_modules/@dekit/cli/bin/dekit";
    assert_eq!(command(npm), "npm install -g @dekit/cli@latest");
    std::fs::create_dir_all(dir.join("web")).unwrap();
    std::fs::write(dir.join("web/package.json"), "{}").unwrap();
    let own = "web/node_modules/@dekit/cli/node_modules/@dekit/mac/dekit";
    assert_eq!(command(own), "npm install @dekit/cli@latest");
    let pnpm = ".pnpm/@dekit+mac@0.12.1/node_modules/@dekit/mac/dekit";
    let global = format!("pnpm/global/5/{pnpm}");
    assert_eq!(command(&global), "pnpm add -g @dekit/cli@latest");
    let own = format!("web/node_modules/{pnpm}");
    assert_eq!(command(&own), "pnpm update --latest @dekit/cli");
    let bun = ".bun/install/global/node_modules/@dekit/cli/dekit";
    assert_eq!(command(bun), "bun add -g @dekit/cli@latest");
    assert_eq!(command(".cargo/bin/dekit"), "cargo install dekit");
    assert_eq!(command("env/bin/dekit"), "pip install -U dekit-cli");
    let uv = "uv/tools/dekit-cli/bin/dekit";
    assert_eq!(command(uv), "uv tool upgrade dekit-cli");
    assert_eq!(command("target/debug/dekit"), "");
  }

  #[test]
  fn releases_are_ordered_by_number() {
    assert!(is_later("0.13.0", "0.12.10"));
    assert!(is_later("0.12.10", "0.12.9"));
    assert!(!is_later("0.12.1", "0.12.1"));
    assert!(!is_later("0.12.1", "0.13.0"));
    assert!(!is_later("0.13.0", "0.14.0-rc.1"));
    assert!(is_later("0.14.0", "0.14.0-rc.1"));
  }

  #[test]
  fn why_a_program_failed_is_in_what_it_printed() {
    let script = b"  % Total\ndekit: checksum mismatch for x.tar.gz\n\n";
    assert_eq!(why(script), "checksum mismatch for x.tar.gz");
    let dekit = b"error: runner failed to start: no\nhint: run it again\n";
    assert_eq!(why(dekit), "runner failed to start: no");
    assert_eq!(why(b""), "");
  }
}
