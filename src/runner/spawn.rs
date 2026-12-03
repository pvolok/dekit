use std::path::Path;

use crate::runner::RunnerSpec;

pub fn spawn_runner(
  runner: &RunnerSpec,
  executable: &Path,
) -> anyhow::Result<()> {
  let exe = dunce::canonicalize(executable)?;
  let dir_str = runner
    .root
    .to_str()
    .expect("validated runner root")
    .to_string();
  let kind = runner.kind.as_str();

  #[cfg(unix)]
  return self::unix::spawn_impl(exe, &dir_str, kind);
  #[cfg(windows)]
  return self::windows::spawn_impl(exe, &dir_str, kind);
}

#[cfg(unix)]
mod unix {
  use std::{ffi::CString, path::PathBuf};

  use anyhow::bail;

  pub fn spawn_impl(exe: PathBuf, dir: &str, kind: &str) -> anyhow::Result<()> {
    let process = daemonize::Daemonize::new().working_directory(dir);

    match process.execute() {
      daemonize::Outcome::Parent(_) => (),
      daemonize::Outcome::Child(_) => {
        // daemonize double-forks, so this process is in a session led
        // by its exited intermediate parent. Take a session of our own:
        // every task inherits it, which lets a force-stop reap the
        // whole tree by session membership. Failure just leaves the
        // reap guard (`sid == pid`) off.
        unsafe {
          libc::setsid();
        }
        exec(&[
          exe.to_str().ok_or_else(|| {
            anyhow::format_err!("Failed to convert exe path: {:?}", exe)
          })?,
          "runner",
          "run",
          "--dir",
          dir,
          "--kind",
          kind,
        ])?
      }
    }

    Ok(())
  }

  #[cfg(unix)]
  fn exec(argv: &[&str]) -> anyhow::Result<()> {
    // Add null terminations to our strings and our argument array,
    // converting them into a C-compatible format.
    let program_cstring = CString::new(
      argv
        .first()
        .ok_or_else(|| anyhow::format_err!("Empty argv"))?
        .as_bytes(),
    )?;
    let arg_cstrings = argv
      .iter()
      .map(|arg| CString::new(arg.as_bytes()))
      .collect::<Result<Vec<_>, _>>()?;
    let mut arg_charptrs: Vec<_> =
      arg_cstrings.iter().map(|arg| arg.as_ptr()).collect();
    arg_charptrs.push(std::ptr::null());

    // Use an `unsafe` block so that we can call directly into C.
    let res =
      unsafe { libc::execvp(program_cstring.as_ptr(), arg_charptrs.as_ptr()) };

    // Handle our error result.
    if res < 0 {
      bail!("Error calling execvp");
    } else {
      // Should never happen.
      panic!("execvp returned unexpectedly")
    }
  }
}

#[cfg(windows)]
mod windows {
  use std::{iter::once, mem::size_of, path::PathBuf};

  use windows::{
    Win32::{
      Foundation::{CloseHandle, ERROR_ACCESS_DENIED},
      System::Threading::{
        CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP,
        CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DETACHED_PROCESS,
        PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, STARTF_USESTDHANDLES,
        STARTUPINFOW,
      },
    },
    core::{PCWSTR, PWSTR},
  };

  /// Starts the runner with nothing of ours: no console, no standard
  /// handles, and no inherited handles at all. std's `Command` spawns
  /// with `bInheritHandles`, which hands over every inheritable handle
  /// the caller has, not only its stdio: a pipe some process gave our
  /// caller to read its output would stay open in the runner for as long
  /// as it runs, and that process would wait for EOF forever.
  pub fn spawn_impl(
    path: PathBuf,
    dir: &str,
    kind: &str,
  ) -> anyhow::Result<()> {
    fn quote(arg: &str) -> String {
      if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_string();
      }
      // CommandLineToArgvW: backslashes double only before a quote.
      let mut out = String::from("\"");
      let mut backslashes = 0;
      for c in arg.chars() {
        match c {
          '\\' => backslashes += 1,
          '"' => {
            out.push_str(&"\\".repeat(backslashes * 2 + 1));
            out.push('"');
            backslashes = 0;
          }
          c => {
            out.push_str(&"\\".repeat(backslashes));
            out.push(c);
            backslashes = 0;
          }
        }
      }
      out.push_str(&"\\".repeat(backslashes * 2));
      out.push('"');
      out
    }
    let exe = path.to_str().ok_or_else(|| {
      anyhow::format_err!("Failed to convert exe path: {path:?}")
    })?;
    let line = [exe, "runner", "run", "--dir", dir, "--kind", kind]
      .iter()
      .map(|arg| quote(arg))
      .collect::<Vec<_>>()
      .join(" ");
    let mut line: Vec<u16> = line.encode_utf16().chain(once(0)).collect();
    let dir_wide: Vec<u16> = dir.encode_utf16().chain(once(0)).collect();
    // STARTF_USESTDHANDLES with null handles: the runner has no stdio,
    // rather than copies of our handle values that it does not own.
    let startup = STARTUPINFOW {
      cb: size_of::<STARTUPINFOW>() as u32,
      dwFlags: STARTF_USESTDHANDLES,
      ..Default::default()
    };
    let mut info = PROCESS_INFORMATION::default();
    let base =
      DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_UNICODE_ENVIRONMENT;
    let mut create = |flags: PROCESS_CREATION_FLAGS| unsafe {
      CreateProcessW(
        None,
        Some(PWSTR(line.as_mut_ptr())),
        None,
        None,
        false,
        flags,
        None,
        PCWSTR(dir_wide.as_ptr()),
        &startup,
        &mut info,
      )
    };
    // Out of our caller's job, when it is in one that allows it (a task
    // of another runner is): the runner outlives whatever started it, and
    // a process in a job cannot start one in another session, which a
    // `session` task is. A job that forbids breaking away refuses the
    // flag with access denied; the runner then stays in it.
    match create(base | CREATE_BREAKAWAY_FROM_JOB) {
      Err(err) if err.code() == ERROR_ACCESS_DENIED.to_hresult() => {
        create(base)?
      }
      res => res?,
    }
    unsafe {
      let _ = CloseHandle(info.hThread);
      let _ = CloseHandle(info.hProcess);
    }
    Ok(())
  }
}
