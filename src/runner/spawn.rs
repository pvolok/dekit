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
  use std::{
    ffi::{CStr, CString},
    io::Read,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::PathBuf,
    ptr::null_mut,
  };

  use crate::process::unix_processes_waiter::UnixProcessesWaiter;

  pub fn spawn_impl(exe: PathBuf, dir: &str, kind: &str) -> anyhow::Result<()> {
    let exe = exe.to_str().ok_or_else(|| {
      anyhow::format_err!("Failed to convert exe path: {:?}", exe)
    })?;
    let argv = [exe, "runner", "run", "--dir", dir, "--kind", kind]
      .into_iter()
      .map(CString::new)
      .collect::<Result<Vec<_>, _>>()?;
    spawn_detached(&argv, &CString::new(dir)?)
  }

  /// The step a detached child failed at, as it reports it: an index
  /// into `STEPS`.
  const FORK: u8 = 0;
  const SETSID: u8 = 1;
  const CHDIR: u8 = 2;
  const STDIO: u8 = 3;
  const EXEC: u8 = 4;
  const STEPS: [&str; 5] =
    ["fork", "setsid", "chdir", "redirect stdio", "exec"];

  /// Starts `argv` (an absolute path first) as a daemon: in `dir`, in a
  /// session of its own that it leads, with stdio on /dev/null, umask
  /// 027, and not this process's child. Returns once it has exec'd, or
  /// with the step that failed.
  ///
  /// This process is multi-threaded, and `fork` copies only the calling
  /// thread: a lock another thread held at that moment stays held in the
  /// child for good. So between `fork` and `exec` or `_exit` the children
  /// make plain system calls only, on what was built before the fork. No
  /// allocation, no std exit path (`std::process::exit` takes a lock
  /// that a thread starting or ending holds), nothing that can wait on
  /// another thread.
  pub(super) fn spawn_detached(
    argv: &[CString],
    dir: &CStr,
  ) -> anyhow::Result<()> {
    anyhow::ensure!(!argv.is_empty(), "nothing to start");
    let mut argv_ptrs: Vec<*const libc::c_char> =
      argv.iter().map(|arg| arg.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());
    // CLOEXEC from the start: a fork on another thread must not inherit
    // it.
    let null_fd = unsafe {
      libc::open(c"/dev/null".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC)
    };
    if null_fd < 0 {
      return Err(std::io::Error::last_os_error().into());
    }
    let _null = unsafe { OwnedFd::from_raw_fd(null_fd) };
    // The grandchild writes the failed step and errno here; on a
    // successful exec the pipe just closes.
    let (mut reader, piped) = std::io::pipe()?;
    // Moved above stdio, which the grandchild replaces. Every other write
    // end must close for the read below to end.
    let writer = unsafe {
      let fd = libc::fcntl(piped.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3);
      if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
      }
      OwnedFd::from_raw_fd(fd)
    };
    drop(piped);
    let report = writer.as_raw_fd();
    let mut empty_set: libc::sigset_t = unsafe { std::mem::zeroed() };
    unsafe { libc::sigemptyset(&mut empty_set) };

    unsafe fn fail(report: libc::c_int, step: u8) -> ! {
      unsafe {
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        let mut msg = [0u8; 5];
        msg[0] = step;
        msg[1..].copy_from_slice(&errno.to_ne_bytes());
        libc::write(report, msg.as_ptr().cast(), msg.len());
        libc::_exit(127);
      }
    }

    let first = UnixProcessesWaiter::fork(
      || unsafe {
        let pid = libc::fork();
        if pid != 0 {
          return pid;
        }
        // The first child: its only job is to leave the grandchild
        // without a parent, so the runner is never this process's
        // zombie.
        match libc::fork() {
          0 => {}
          pid if pid < 0 => fail(report, FORK),
          _ => libc::_exit(0),
        }
        // A session of its own, which every task inherits: a force-stop
        // reaps the whole tree by session membership. First, while every
        // signal is still blocked: until then it is in the caller's
        // process group, where a Ctrl-C or hangup at the terminal would
        // reach it.
        if libc::setsid() < 0 {
          fail(report, SETSID);
        }
        for signo in [
          libc::SIGCHLD,
          libc::SIGHUP,
          libc::SIGINT,
          libc::SIGQUIT,
          libc::SIGTERM,
          libc::SIGALRM,
          libc::SIGPIPE,
        ] {
          libc::signal(signo, libc::SIG_DFL);
        }
        libc::pthread_sigmask(libc::SIG_SETMASK, &empty_set, null_mut());
        if libc::chdir(dir.as_ptr()) != 0 {
          fail(report, CHDIR);
        }
        libc::umask(0o027);
        for fd in 0..3 {
          // dup2 onto the same fd would keep close-on-exec.
          let result = if fd == null_fd {
            libc::fcntl(fd, libc::F_SETFD, 0)
          } else {
            libc::dup2(null_fd, fd)
          };
          if result < 0 {
            fail(report, STDIO);
          }
        }
        libc::execv(argv_ptrs[0], argv_ptrs.as_ptr());
        fail(report, EXEC)
      },
      Box::new(|_| {}),
    )?;
    drop(writer);
    // How the first child ended, when this process reaps it itself.
    let mut first_status = None;
    if !UnixProcessesWaiter::installed() {
      let pid: i32 = first.as_raw_nonzero().into();
      let mut status = 0;
      // The first child only forks and exits, so this returns.
      loop {
        if unsafe { libc::waitpid(pid, &mut status, 0) } == pid {
          first_status = Some(status);
          break;
        }
        if std::io::Error::last_os_error().kind()
          != std::io::ErrorKind::Interrupted
        {
          break;
        }
      }
    }

    let mut msg = Vec::new();
    reader.read_to_end(&mut msg)?;
    match msg[..] {
      // Killed before it could fork: no runner, and nothing reported.
      [] if first_status.is_some_and(|status| {
        !libc::WIFEXITED(status) || libc::WEXITSTATUS(status) != 0
      }) =>
      {
        anyhow::bail!("starting the runner failed: its starter was killed")
      }
      [] => Ok(()),
      [step, a, b, c, d] => {
        let step = STEPS.get(step as usize).copied().unwrap_or("start");
        let err =
          std::io::Error::from_raw_os_error(i32::from_ne_bytes([a, b, c, d]));
        anyhow::bail!("starting the runner failed at {step}: {err}")
      }
      _ => anyhow::bail!("starting the runner failed: a garbled report"),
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

#[cfg(all(test, unix))]
mod tests {
  use std::{ffi::CString, time::Duration};

  use super::unix::spawn_detached;
  use crate::test_util::TempDir;

  fn sh(script: &str) -> Vec<CString> {
    ["/bin/sh", "-c", script]
      .into_iter()
      .map(|arg| CString::new(arg).unwrap())
      .collect()
  }

  fn cstr(path: &std::path::Path) -> CString {
    CString::new(path.to_str().unwrap()).unwrap()
  }

  /// Waits for `path` to hold a whole line.
  fn read_line(path: &std::path::Path) -> String {
    for _ in 0..500 {
      if let Ok(text) = std::fs::read_to_string(path)
        && text.ends_with('\n')
      {
        return text.trim_end().to_string();
      }
      std::thread::sleep(Duration::from_millis(10));
    }
    panic!("{} never written", path.display());
  }

  #[test]
  fn detached_child_leads_its_session_in_its_dir() {
    let tmp = TempDir::new("spawn-detached");
    let dir = std::fs::canonicalize(&tmp.0).unwrap();
    // stdin is /dev/null, so `cat` ends at once.
    spawn_detached(
      &sh(
        "umask > mask; cat > stdin; pwd -P > dir; echo $$ > pid; exec sleep 30",
      ),
      &cstr(&dir),
    )
    .unwrap();
    let pid: libc::pid_t = read_line(&dir.join("pid")).parse().unwrap();
    let sid = unsafe { libc::getsid(pid) };
    unsafe { libc::kill(pid, libc::SIGKILL) };
    assert_eq!(sid, pid);
    assert_eq!(read_line(&dir.join("dir")), dir.to_str().unwrap());
    // Shells print it as 0027 or 027.
    let mask = read_line(&dir.join("mask"));
    assert_eq!(u32::from_str_radix(&mask, 8), Ok(0o027), "{mask}");
    assert_eq!(std::fs::read_to_string(dir.join("stdin")).unwrap(), "");
  }

  #[test]
  fn failed_exec_is_reported() {
    let tmp = TempDir::new("spawn-noexec");
    let argv = vec![CString::new("/nonexistent/dekit").unwrap()];
    let err = spawn_detached(&argv, &cstr(&tmp.0)).unwrap_err();
    assert!(err.to_string().contains("failed at exec"), "{err}");
  }

  #[test]
  fn failed_chdir_is_reported() {
    let tmp = TempDir::new("spawn-nodir");
    let err =
      spawn_detached(&sh(":"), &cstr(&tmp.0.join("missing"))).unwrap_err();
    assert!(err.to_string().contains("failed at chdir"), "{err}");
  }

  /// Spawning while other threads start and end, the setting of the old
  /// hang (a lock such a thread held at the fork, waited on forever by
  /// the child). Only a smoke test: that race was too rare to reproduce
  /// on demand, and the guard against it is that the children make only
  /// plain system calls.
  #[test]
  fn spawning_while_threads_churn_never_hangs() {
    let tmp = TempDir::new("spawn-churn");
    let dir = cstr(&tmp.0);
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let churn = {
      let stop = stop.clone();
      std::thread::spawn(move || {
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
          std::thread::spawn(|| {}).join().unwrap();
        }
      })
    };
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
      for _ in 0..200 {
        spawn_detached(&sh(":"), &dir).unwrap();
      }
      done.send(()).unwrap();
    });
    let result = finished.recv_timeout(Duration::from_secs(60));
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    churn.join().unwrap();
    result.expect("a spawn hung");
  }
}
