use std::{
  ffi::CString,
  os::fd::{FromRawFd, OwnedFd},
  ptr::{null, null_mut},
};

use std::os::fd::{AsRawFd, RawFd};

use rustix::{
  fs::{Mode, OFlags},
  termios::Pid,
};
use tokio::io::unix::AsyncFd;

use crate::{
  kernel::task::{ExitInfo, TaskId},
  process::{
    process::{Io, Process},
    unix_processes_waiter::UnixProcessesWaiter,
  },
  term::Winsize,
};

use super::process_spec::ProcessSpec;

pub struct UnixProcess {
  pub pid: Pid,
  /// The PTY master, or for `pty: false` our end of a socket pair whose
  /// other end is the child's stdin, stdout and stderr.
  master: AsyncFd<OwnedFd>,
  pty: bool,
  /// It has exited and left nothing in its process group, whose number
  /// may be another's by now: there is nothing to signal.
  group_gone: bool,
}

/// The user a task runs as (`user:`), looked up before the fork: the
/// child may not allocate or take locks.
struct RunAs {
  uid: libc::uid_t,
  gid: libc::gid_t,
  groups: Vec<libc::gid_t>,
  /// Only root can change users; a runner that already is the user
  /// changes nothing.
  switch: bool,
  env: Vec<(String, Option<String>)>,
}

impl RunAs {
  fn lookup(name: &str) -> std::io::Result<RunAs> {
    use std::ffi::CStr;
    use std::io::{Error, ErrorKind};
    let c_name = CString::new(name)?;
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    let mut found: *mut libc::passwd = null_mut();
    let rc = unsafe {
      libc::getpwnam_r(
        c_name.as_ptr(),
        &mut pwd,
        buf.as_mut_ptr(),
        buf.len(),
        &mut found,
      )
    };
    if rc != 0 {
      return Err(Error::from_raw_os_error(rc));
    }
    if found.is_null() {
      return Err(Error::new(
        ErrorKind::NotFound,
        format!("there is no user '{name}'"),
      ));
    }
    let text = |p: *const libc::c_char| {
      (!p.is_null())
        .then(|| unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
    };
    let euid = unsafe { libc::geteuid() };
    if euid != 0 && pwd.pw_uid != euid {
      return Err(Error::new(
        ErrorKind::PermissionDenied,
        format!("running as '{name}' needs a runner started as root"),
      ));
    }
    let mut groups = Vec::new();
    if euid == 0 {
      let mut n: libc::c_int = 32;
      loop {
        let mut list = vec![0 as libc::gid_t; n as usize];
        let before = n;
        let rc = unsafe {
          libc::getgrouplist(
            c_name.as_ptr(),
            pwd.pw_gid as _,
            list.as_mut_ptr() as _,
            &mut n,
          )
        };
        if rc >= 0 {
          list.truncate(n as usize);
          groups = list;
          break;
        }
        // Linux says how many it needs; macOS leaves `n` as it was.
        n = n.max(before * 2);
        if n > 65536 {
          return Err(Error::other(format!("too many groups for '{name}'")));
        }
      }
    }
    let mut env = vec![
      ("USER".to_string(), Some(name.to_string())),
      ("LOGNAME".to_string(), Some(name.to_string())),
    ];
    if let Some(home) = text(pwd.pw_dir) {
      env.push(("HOME".to_string(), Some(home)));
    }
    if let Some(shell) = text(pwd.pw_shell) {
      env.push(("SHELL".to_string(), Some(shell)));
    }
    Ok(RunAs {
      uid: pwd.pw_uid,
      gid: pwd.pw_gid,
      groups,
      switch: euid == 0,
      env,
    })
  }
}

impl UnixProcess {
  pub fn spawn(
    _id: TaskId,
    spec: &ProcessSpec,
    size: Winsize,
    on_wait_returned: Box<dyn Fn(ExitInfo) + Send + Sync>,
  ) -> std::io::Result<Self> {
    if spec.session.is_some() {
      return Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "'session' runs a program on a Windows desktop; on this system use \
         'user'",
      ));
    }
    let run_as = spec.user.as_deref().map(RunAs::lookup).transpose()?;
    let prog = CString::new(spec.prog.as_str()).unwrap_or_default();

    let mut argv: Vec<CString> = Vec::new();
    argv.push(prog.clone());
    for arg in &spec.args {
      argv.push(CString::new(arg.as_str()).unwrap_or_default());
    }
    let argv_ptrs = {
      let mut v: Vec<*const libc::c_char> =
        argv.iter().map(|a| a.as_ptr()).collect();
      v.push(null());
      v
    };

    let cwd_c = spec
      .get_cwd()
      .as_ref()
      .map(|cwd| CString::new(cwd.as_str()).unwrap_or_default());

    // The user's identity first, so that the task's own `env` wins.
    let mut env = run_as.as_ref().map(|r| r.env.clone()).unwrap_or_default();
    env.extend(spec.child_env());
    let env = child_environ(env)?;
    let env_ptrs = c_ptrs(&env);
    // What the child says on the task's screen when it cannot start.
    let errors = ErrnoText::new();
    let cannot_run = format!("dekit: {}: ", spec.prog).into_bytes();
    let cannot_cd = cwd_c
      .as_ref()
      .map(|cwd| format!("dekit: cd {}: ", cwd.to_string_lossy()).into_bytes())
      .unwrap_or_default();

    let mut empty_set: libc::sigset_t = unsafe { std::mem::zeroed() };
    unsafe { libc::sigemptyset(&mut empty_set) };

    // Both ends are close-on-exec from the call that opens them: a task
    // forked on another thread meanwhile must not inherit this terminal.
    // The child gets the slave only as 0, 1 and 2. `ptsname` fills our
    // own buffer (`ptsname_r` or an ioctl), so threads do not share it.
    // Without a terminal a socket pair takes its place (one fd, as a
    // master is, so a live upgrade hands it over the same way).
    let (master, slave) = if spec.pty {
      let flags = OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC;
      let master = rustix::fs::open(c"/dev/ptmx", flags, Mode::empty())?;
      rustix::pty::grantpt(&master)?;
      rustix::pty::unlockpt(&master)?;
      let slave_name = rustix::pty::ptsname(&master, Vec::new())?;
      let slave =
        rustix::fs::open(slave_name.as_c_str(), flags, Mode::empty())?;
      rustix::termios::tcsetwinsize(&slave, size.into())?;
      (master, slave)
    } else {
      #[cfg(not(target_vendor = "apple"))]
      let flags = rustix::net::SocketFlags::CLOEXEC;
      // macOS has no SOCK_CLOEXEC: it is set right after, a window in
      // which a fork on another thread could inherit the pair.
      #[cfg(target_vendor = "apple")]
      let flags = rustix::net::SocketFlags::empty();
      let (a, b) = rustix::net::socketpair(
        rustix::net::AddressFamily::UNIX,
        rustix::net::SocketType::STREAM,
        flags,
        None,
      )?;
      #[cfg(target_vendor = "apple")]
      for fd in [&a, &b] {
        rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::CLOEXEC)?;
      }
      (a, b)
    };
    let pty = spec.pty;
    let master_flags = rustix::fs::fcntl_getfl(&master)?;
    rustix::fs::fcntl_setfl(&master, master_flags | OFlags::NONBLOCK)?;
    let slave_fd = slave.as_raw_fd();

    let pid = UnixProcessesWaiter::fork(
      || unsafe {
        let pid = libc::fork();

        if pid == 0 {
          if libc::setsid() < 0
            || (pty && libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0) < 0)
          {
            libc::_exit(1);
          }
          // The terminal is the user's, as login gives it: a program
          // opening /dev/tty needs to own it.
          if let Some(run_as) = &run_as
            && run_as.switch
            && pty
          {
            libc::fchown(slave_fd, run_as.uid, !0);
          }
          for fd in 0..3 {
            // dup2 onto the same fd would keep close-on-exec.
            let result = if fd == slave_fd {
              libc::fcntl(fd, libc::F_SETFD, 0)
            } else {
              libc::dup2(slave_fd, fd)
            };
            if result < 0 {
              libc::_exit(1);
            }
          }
          if let Some(run_as) = &run_as
            && run_as.switch
            && (libc::setgroups(
              run_as.groups.len() as _,
              run_as.groups.as_ptr(),
            ) < 0
              || libc::setgid(run_as.gid) < 0
              || libc::setuid(run_as.uid) < 0)
          {
            errors.write(b"dekit: switching user: ");
            libc::_exit(1);
          }

          reset_signals(&empty_set);

          if let Some(cwd) = &cwd_c
            && libc::chdir(cwd.as_ptr()) != 0
          {
            errors.write(&cannot_cd);
            libc::_exit(1);
          }

          set_environ(&env_ptrs);
          libc::execvp(prog.as_ptr(), argv_ptrs.as_ptr());
          errors.write(&cannot_run);
          libc::_exit(1);
        }
        pid
      },
      on_wait_returned,
    )?;
    drop(slave);

    Ok(UnixProcess {
      pid,
      master: AsyncFd::new(master)?,
      pty,
      group_gone: false,
    })
  }
}

/// Runs `argv` on a task's behalf (its ready or stop command): in the
/// task's cwd and env, stdio on /dev/null, in a process group of its own.
/// Only the reaper waits for it; `on_exit` gets its exit, 127 when it
/// could not be run.
pub fn spawn_command(
  argv: &[String],
  spec: &ProcessSpec,
  on_exit: Box<dyn Fn(ExitInfo) + Send + Sync>,
) -> std::io::Result<Pid> {
  // Everything the child uses is made here: between fork and exec it
  // must not allocate or take locks another thread may hold.
  let argv = argv
    .iter()
    .map(|arg| CString::new(arg.as_str()))
    .collect::<Result<Vec<_>, _>>()?;
  let Some(prog) = argv.first() else {
    return Err(std::io::Error::new(
      std::io::ErrorKind::InvalidInput,
      "empty command",
    ));
  };
  let argv_ptrs: Vec<*const libc::c_char> = argv
    .iter()
    .map(|arg| arg.as_ptr())
    .chain(std::iter::once(null()))
    .collect();
  let cwd = spec.cwd.as_deref().map(CString::new).transpose()?;
  let env = child_environ(spec.env.clone())?;
  let env_ptrs = c_ptrs(&env);
  // CLOEXEC from the start: a fork on another thread must not inherit it.
  let null_fd = unsafe {
    libc::open(c"/dev/null".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC)
  };
  if null_fd < 0 {
    return Err(std::io::Error::last_os_error());
  }
  let _null = unsafe { OwnedFd::from_raw_fd(null_fd) };
  let mut empty_set: libc::sigset_t = unsafe { std::mem::zeroed() };
  unsafe { libc::sigemptyset(&mut empty_set) };

  UnixProcessesWaiter::fork(
    || unsafe {
      let pid = libc::fork();
      if pid == 0 {
        reset_signals(&empty_set);
        libc::setpgid(0, 0);
        for fd in 0..3 {
          if fd == null_fd {
            libc::fcntl(fd, libc::F_SETFD, 0);
          } else {
            libc::dup2(null_fd, fd);
          }
        }
        if let Some(cwd) = &cwd
          && libc::chdir(cwd.as_ptr()) != 0
        {
          libc::_exit(127);
        }
        set_environ(&env_ptrs);
        libc::execvp(prog.as_ptr(), argv_ptrs.as_ptr());
        libc::_exit(127);
      }
      pid
    },
    on_exit,
  )
}

impl UnixProcess {
  /// Takes over a child and its PTY master inherited across an exec. The
  /// fd is already non-blocking. Unlike `spawn`, the caller registers
  /// for the exit: the child may already be reaped, which `exited` says.
  pub fn adopt(
    pid: u32,
    master_fd: RawFd,
    pty: bool,
    exited: bool,
  ) -> std::io::Result<Self> {
    let pid = Pid::from_raw(pid as i32).ok_or_else(|| {
      std::io::Error::new(std::io::ErrorKind::InvalidInput, "pid 0")
    })?;
    let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
    Ok(UnixProcess {
      pid,
      master: AsyncFd::new(master)?,
      pty,
      group_gone: exited && !signal_group(pid, 0),
    })
  }

  pub fn master_fd(&self) -> RawFd {
    self.master.as_raw_fd()
  }
}

/// Signals the process group of a child that has exited; false if nothing
/// is left in it. Its number is not given out again while something is.
fn signal_group(pid: Pid, sig: i32) -> bool {
  let pid: i32 = pid.as_raw_nonzero().into();
  let sent = unsafe { libc::kill(-pid, sig) } == 0;
  sent || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

impl Process for UnixProcess {
  /// A terminal hangs up when its session leader exits, and the kernel
  /// sends the rest of the session SIGHUP. Without one, so does this.
  fn on_exited(&mut self) {
    let sig = if self.pty { 0 } else { libc::SIGHUP };
    self.group_gone = !signal_group(self.pid, sig);
  }

  fn pid(&self) -> u32 {
    let raw: i32 = self.pid.as_raw_nonzero().into();
    raw as u32
  }

  async fn io(&mut self, output: Option<&mut [u8]>, input: &[u8]) -> Io {
    let read = async {
      match output {
        Some(buf) => loop {
          let mut ready = self.master.readable().await?;
          let read =
            |fd: &AsyncFd<OwnedFd>| Ok(rustix::io::read(fd, &mut *buf)?);
          if let Ok(result) = ready.try_io(read) {
            break result;
          }
        },
        None => std::future::pending().await,
      }
    };
    let write = async {
      loop {
        let mut ready = self.master.writable().await?;
        let write = |fd: &AsyncFd<OwnedFd>| Ok(rustix::io::write(fd, input)?);
        if let Ok(result) = ready.try_io(write) {
          break result;
        }
      }
    };
    tokio::select! {
      read = read => Io::Read(read),
      written = write, if !input.is_empty() => Io::Written(written),
    }
  }

  fn send_signal(&mut self, sig: i32, group: bool) -> std::io::Result<()> {
    // `spawn` puts the child in its own session/process group (pgid == pid).
    // Signaling the whole group reaches children that outlive the shell — e.g.
    // `sh -c "...; tail -f /dev/null"`, which would otherwise keep the pty slave
    // open so the master never EOFs and the task never reports as stopped.
    if self.group_gone {
      return Ok(());
    }
    let pid: i32 = self.pid.as_raw_nonzero().into();
    // They also outlive the leader's collection, so the group comes first.
    if !(group && unsafe { libc::kill(-pid, sig) } == 0) {
      UnixProcessesWaiter::kill(self.pid, sig, group);
    }
    Ok(())
  }

  async fn kill(&mut self, group: bool) -> std::io::Result<()> {
    self.send_signal(libc::SIGKILL, group)
  }

  fn resize(&mut self, size: Winsize) -> std::io::Result<()> {
    if self.pty {
      rustix::termios::tcsetwinsize(&self.master, size.into())?;
    }
    Ok(())
  }
}

// A child forked from the runner, which is multi-threaded, has only the
// thread that forked: a lock another thread held at the fork stays held
// for good. So between fork and exec a child makes plain system calls
// only, on what these build before the fork.

/// What a forked child sets back to the default before it execs. A
/// handler goes at exec anyway, but an ignored signal stays ignored, and
/// every Rust program ignores SIGPIPE: left so, a task's `yes | head`
/// would complain of broken pipes.
const CHILD_DEFAULT_SIGNALS: [libc::c_int; 7] = [
  libc::SIGCHLD,
  libc::SIGHUP,
  libc::SIGINT,
  libc::SIGQUIT,
  libc::SIGTERM,
  libc::SIGALRM,
  libc::SIGPIPE,
];

/// In a forked child: the signals above at their default, none blocked.
/// `empty_set` is an empty set made before the fork.
pub(crate) unsafe fn reset_signals(empty_set: &libc::sigset_t) {
  unsafe {
    for signo in CHILD_DEFAULT_SIGNALS {
      libc::signal(signo, libc::SIG_DFL);
    }
    libc::pthread_sigmask(libc::SIG_SETMASK, empty_set, null_mut());
  }
}

/// This process's environment with `changes` applied in order (`None`
/// unsets), as the `KEY=value` strings a child's `environ` points at. A
/// name that is empty or holds `=`, or a NUL anywhere, cannot be passed
/// on: an error naming the variable, not a mangled entry.
pub(super) fn child_environ(
  changes: impl IntoIterator<Item = (String, Option<String>)>,
) -> std::io::Result<Vec<CString>> {
  use std::ffi::OsString;
  use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

  let mut env: std::collections::BTreeMap<OsString, OsString> =
    std::env::vars_os().collect();
  for (key, value) in changes {
    if key.is_empty()
      || key.contains(['=', '\0'])
      || value.as_deref().is_some_and(|value| value.contains('\0'))
    {
      return Err(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!("env {key:?}: a name cannot be empty or hold '=', and no NUL"),
      ));
    }
    match value {
      Some(value) => {
        env.insert(key.into(), value.into());
      }
      None => {
        env.remove(std::ffi::OsStr::new(&key));
      }
    }
  }
  env
    .into_iter()
    .map(|(key, value)| {
      let mut entry = key.into_vec();
      entry.push(b'=');
      entry.extend_from_slice(value.as_bytes());
      Ok(CString::new(entry)?)
    })
    .collect()
}

/// A null-terminated array of `strings`, for exec and `environ`.
pub(super) fn c_ptrs(strings: &[CString]) -> Vec<*const libc::c_char> {
  strings
    .iter()
    .map(|string| string.as_ptr())
    .chain(std::iter::once(null()))
    .collect()
}

/// In a forked child: makes `env` (from `c_ptrs`) the environment, as
/// std's `Command` does, so execvp searches the new PATH.
unsafe fn set_environ(env: &[*const libc::c_char]) {
  unsafe {
    #[cfg(target_vendor = "apple")]
    {
      *libc::_NSGetEnviron() = env.as_ptr() as *mut *mut libc::c_char;
    }
    #[cfg(not(target_vendor = "apple"))]
    {
      unsafe extern "C" {
        static mut environ: *const *const libc::c_char;
      }
      environ = env.as_ptr();
    }
  }
}

/// The texts of the errors a child can meet starting a task, made
/// before the fork: `strerror`, as `perror` uses, is not safe after it.
struct ErrnoText(Vec<(i32, String)>);

impl ErrnoText {
  fn new() -> Self {
    let errnos = [
      libc::ENOENT,
      libc::EACCES,
      libc::EPERM,
      libc::ENOEXEC,
      libc::ENOTDIR,
      libc::EISDIR,
      libc::ELOOP,
      libc::ENAMETOOLONG,
      libc::E2BIG,
      libc::ENOMEM,
      libc::ETXTBSY,
      libc::EINVAL,
      libc::EAGAIN,
      libc::EIO,
    ];
    ErrnoText(
      errnos
        .into_iter()
        .map(|errno| {
          (errno, std::io::Error::from_raw_os_error(errno).to_string())
        })
        .collect(),
    )
  }

  /// In a forked child: `prefix` and the last error to stderr, a line.
  unsafe fn write(&self, prefix: &[u8]) {
    let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    let put = |bytes: &[u8]| unsafe {
      libc::write(2, bytes.as_ptr().cast(), bytes.len());
    };
    put(prefix);
    match self.0.iter().find(|(known, _)| *known == errno) {
      Some((_, text)) => put(text.as_bytes()),
      None => {
        put(b"os error ");
        let mut digits = [0u8; 10];
        let mut at = digits.len();
        let mut n = errno.unsigned_abs();
        loop {
          at -= 1;
          digits[at] = b'0' + (n % 10) as u8;
          n /= 10;
          if n == 0 {
            break;
          }
        }
        put(&digits[at..]);
      }
    }
    put(b"\n");
  }
}

#[cfg(test)]
mod tests {
  use std::os::fd::IntoRawFd;
  use std::time::{Duration, Instant};

  use crate::process::process_spec::ProcessSpec;
  use crate::term::Winsize;

  use super::*;

  // The shell forks `sleep` as a child that inherits the pty. A group SIGTERM
  // must reap the child too; otherwise the orphan keeps the slave open and the
  // master never EOFs — the "task won't stop" bug. (Exit is detected here via
  // the pty EOF, not the SIGCHLD waiter, which is only set up in the real app.)
  #[tokio::test]
  async fn group_signal_reaps_lingering_child() {
    let spec = ProcessSpec::from_argv(vec![
      "sh".into(),
      "-c".into(),
      "echo hi; sleep 100; true".into(),
    ]);
    let size = Winsize {
      x: 80,
      y: 24,
      x_px: 0,
      y_px: 0,
    };
    let mut proc =
      UnixProcess::spawn(TaskId(0), &spec, size, Box::new(|_| {})).unwrap();

    // Let the shell print and fork the child before signaling.
    let mut buf = [0u8; 1024];
    tokio::time::timeout(Duration::from_secs(2), proc.read(&mut buf))
      .await
      .expect("no initial output")
      .expect("read failed");
    tokio::time::sleep(Duration::from_millis(100)).await;

    proc.send_signal(libc::SIGTERM, true).unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    let eof = loop {
      let remaining = deadline.saturating_duration_since(Instant::now());
      if remaining.is_zero() {
        break false;
      }
      match tokio::time::timeout(remaining, proc.read(&mut buf)).await {
        Err(_) => break false,
        Ok(Ok(0)) | Ok(Err(_)) => break true,
        Ok(Ok(_)) => continue,
      }
    };

    // Reap any straggler if the assert is about to fail.
    unsafe {
      libc::kill(-(proc.pid() as i32), libc::SIGKILL);
    }
    assert!(eof, "group SIGTERM should kill the child and EOF the pty");
  }

  /// What a program leaves in its group when it exits is still signalled;
  /// once it leaves nothing, its number is not.
  #[tokio::test]
  async fn a_group_is_signalled_only_while_it_has_members() {
    for (script, gone) in [("exit", true), ("sleep 100 & exit", false)] {
      let script = format!("trap '' HUP; {script}");
      let argv = vec!["sh".into(), "-c".into(), script.clone()];
      let spec = ProcessSpec::from_argv(argv);
      let mut proc =
        UnixProcess::spawn(TaskId(0), &spec, size(), Box::new(|_| {})).unwrap();
      let options = rustix::process::WaitOptions::empty();
      // Fails once it is gone if another test's reaper collected it.
      let _ = rustix::process::waitpid(Some(proc.pid), options);
      proc.on_exited();
      assert_eq!(proc.group_gone, gone, "{script}");
      // So it is for the runner a live upgrade hands it to.
      let master = proc.master.get_ref().try_clone().unwrap().into_raw_fd();
      let adopted = UnixProcess::adopt(proc.pid(), master, true, true).unwrap();
      assert_eq!(adopted.group_gone, gone, "{script}, adopted");
      proc.send_signal(libc::SIGKILL, true).unwrap();
      read_to_eof(&mut proc).await;
    }
  }

  fn size() -> Winsize {
    Winsize {
      x: 80,
      y: 24,
      x_px: 0,
      y_px: 0,
    }
  }

  async fn read_to_eof(proc: &mut UnixProcess) -> Vec<u8> {
    tokio::time::timeout(Duration::from_secs(5), async {
      let mut output = Vec::new();
      let mut buf = [0u8; 4096];
      loop {
        match proc.read(&mut buf).await {
          Ok(0) | Err(_) => break output,
          Ok(n) => output.extend_from_slice(&buf[..n]),
        }
      }
    })
    .await
    .expect("no EOF")
  }

  // `pty: false`: no terminal, and the bytes as written (no `\r` added),
  // stderr in the same stream.
  #[tokio::test]
  async fn without_a_pty_output_is_the_programs_own_bytes() {
    let mut spec = ProcessSpec::from_argv(vec![
      "sh".into(),
      "-c".into(),
      "if [ -t 1 ]; then echo tty; else echo no-tty; fi; echo err >&2; \
       printf 'a\\nb'"
        .into(),
    ]);
    spec.pty = false;
    let mut proc =
      UnixProcess::spawn(TaskId(0), &spec, size(), Box::new(|_| {})).unwrap();
    // A pipe task gets no terminal identity from dekit either.
    assert_eq!(
      String::from_utf8_lossy(&read_to_eof(&mut proc).await),
      "no-tty\nerr\na\nb"
    );
    // Resizing a socket is not an error: there is no terminal to resize.
    proc.resize(size()).unwrap();
  }

  // When the program exits, the rest of its group gets SIGHUP, as a
  // terminal's session would: the background `sleep` lets go of the pipe.
  #[tokio::test]
  async fn without_a_pty_the_group_is_hung_up_on_exit() {
    let mut spec = ProcessSpec::from_argv(vec![
      "sh".into(),
      "-c".into(),
      "sleep 100 & echo started".into(),
    ]);
    spec.pty = false;
    let mut proc =
      UnixProcess::spawn(TaskId(0), &spec, size(), Box::new(|_| {})).unwrap();
    let mut buf = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_secs(2), proc.read(&mut buf))
      .await
      .expect("no output")
      .unwrap();
    assert!(n > 0);
    tokio::time::sleep(Duration::from_millis(200)).await;
    proc.on_exited();
    let eof = tokio::time::timeout(Duration::from_secs(3), async {
      loop {
        match proc.read(&mut buf).await {
          Ok(0) | Err(_) => break,
          Ok(_) => continue,
        }
      }
    })
    .await
    .is_ok();
    unsafe { libc::kill(-(proc.pid() as i32), libc::SIGKILL) };
    assert!(eof, "the background sleep kept the pipe open");
  }

  fn current_user() -> String {
    let pw = unsafe { libc::getpwuid(libc::geteuid()) };
    assert!(!pw.is_null());
    unsafe { std::ffi::CStr::from_ptr((*pw).pw_name) }
      .to_string_lossy()
      .into_owned()
  }

  // `user:` naming the runner's own user needs no root, and the program
  // sees that user's identity.
  #[tokio::test]
  async fn user_sets_the_users_identity() {
    let me = current_user();
    let mut spec = ProcessSpec::from_argv(vec![
      "sh".into(),
      "-c".into(),
      "printf '%s %s %s' \"$USER\" \"$LOGNAME\" \"$(id -un)\"".into(),
    ]);
    spec.pty = false;
    spec.user = Some(me.clone());
    spec.env("USER", "from-the-task");
    let mut proc =
      UnixProcess::spawn(TaskId(0), &spec, size(), Box::new(|_| {})).unwrap();
    // The task's own `env` wins over the user's identity.
    assert_eq!(
      String::from_utf8_lossy(&read_to_eof(&mut proc).await),
      format!("from-the-task {me} {me}")
    );
  }

  // Rust ignores SIGPIPE, and an ignored signal survives exec: a task
  // must get it back, or a writer to a closed pipe errors instead of
  // quietly ending.
  #[tokio::test]
  async fn tasks_get_sigpipe_back() {
    let mut spec = ProcessSpec::from_argv(vec![
      "sh".into(),
      "-c".into(),
      "yes | head -n 1".into(),
    ]);
    spec.pty = false;
    let mut proc =
      UnixProcess::spawn(TaskId(0), &spec, size(), Box::new(|_| {})).unwrap();
    assert_eq!(
      String::from_utf8_lossy(&read_to_eof(&mut proc).await),
      "y\n"
    );
  }

  // The env is set before the fork: changes apply in order, `None`
  // unsets, and the rest of the runner's env is passed on.
  #[tokio::test]
  async fn tasks_get_the_runners_env_with_their_changes() {
    let mut spec = ProcessSpec::from_argv(vec![
      "sh".into(),
      "-c".into(),
      "printf '%s|%s|%s' \"$DEKIT_T_SET\" \"${HOME:-unset}\" \"${PATH:+path}\""
        .into(),
    ]);
    spec.pty = false;
    spec.env("DEKIT_T_SET", "value");
    spec.env_remove("HOME");
    let mut proc =
      UnixProcess::spawn(TaskId(0), &spec, size(), Box::new(|_| {})).unwrap();
    assert_eq!(
      String::from_utf8_lossy(&read_to_eof(&mut proc).await),
      "value|unset|path"
    );
  }

  #[test]
  fn an_env_name_that_cannot_be_passed_on_is_an_error() {
    for (key, value) in [("A=B", "x"), ("", "x"), ("NUL", "a\0b")] {
      let mut spec = ProcessSpec::from_argv(vec!["true".into()]);
      spec.env(key, value);
      let err = UnixProcess::spawn(TaskId(0), &spec, size(), Box::new(|_| {}))
        .err()
        .expect("must be refused");
      assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
      assert!(err.to_string().contains(&format!("{key:?}")), "{err}");
    }
  }

  // A program that cannot be run says why on the task's screen.
  #[tokio::test]
  async fn a_missing_program_says_why() {
    let mut spec = ProcessSpec::from_argv(vec!["dekit-no-such-program".into()]);
    spec.pty = false;
    let mut proc =
      UnixProcess::spawn(TaskId(0), &spec, size(), Box::new(|_| {})).unwrap();
    let said =
      String::from_utf8_lossy(&read_to_eof(&mut proc).await).into_owned();
    assert!(
      said
        .starts_with("dekit: dekit-no-such-program: No such file or directory"),
      "{said}"
    );
  }

  #[test]
  fn user_that_does_not_exist_is_an_error() {
    let mut spec = ProcessSpec::from_argv(vec!["true".into()]);
    spec.user = Some("dekit-no-such-user".into());
    let err = UnixProcess::spawn(TaskId(0), &spec, size(), Box::new(|_| {}))
      .err()
      .expect("an unknown user must fail");
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    assert!(err.to_string().contains("dekit-no-such-user"), "{err}");
  }

  #[test]
  fn another_user_needs_a_root_runner() {
    if unsafe { libc::geteuid() } == 0 {
      return;
    }
    let mut spec = ProcessSpec::from_argv(vec!["true".into()]);
    spec.user = Some("root".into());
    let err = UnixProcess::spawn(TaskId(0), &spec, size(), Box::new(|_| {}))
      .err()
      .expect("switching users without root must fail");
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
  }

  #[test]
  fn session_is_refused_off_windows() {
    let mut spec = ProcessSpec::from_argv(vec!["true".into()]);
    spec.session = Some(crate::process::process_spec::SessionToken::Admin);
    let err = UnixProcess::spawn(TaskId(0), &spec, size(), Box::new(|_| {}))
      .err()
      .expect("session: must be refused");
    assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
  }

  // Tasks spawned at the same moment on several threads, as `dekit up`
  // starts them. A pty leaked from another task shows up as a terminal
  // past fd 2. Only terminals are looked for: tests running alongside may
  // hold other fds open that any child inherits.
  #[test]
  fn tasks_started_together_see_only_their_own_terminal() {
    const TASKS: usize = 8;
    const ROUNDS: usize = 5;
    // `read` keeps each task's terminal open until every task has looked.
    let spec = ProcessSpec::from_argv(vec![
      "sh".into(),
      "-c".into(),
      "for fd in $(ls /dev/fd); do \
         [ \"$fd\" -gt 2 ] && [ -t \"$fd\" ] && echo \"terminal at $fd\"; \
       done; echo checked; read line"
        .into(),
    ]);
    let size = Winsize {
      x: 80,
      y: 24,
      x_px: 0,
      y_px: 0,
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    for _ in 0..ROUNDS {
      let barrier = std::sync::Barrier::new(TASKS);
      let mut procs: Vec<UnixProcess> = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..TASKS)
          .map(|_| {
            scope.spawn(|| {
              let _runtime = runtime.enter();
              barrier.wait();
              UnixProcess::spawn(TaskId(0), &spec, size, Box::new(|_| {}))
                .unwrap()
            })
          })
          .collect();
        threads
          .into_iter()
          .map(|thread| thread.join().unwrap())
          .collect()
      });

      let outputs: Vec<String> = runtime.block_on(async {
        let mut outputs = Vec::new();
        for proc in &mut procs {
          let mut output = Vec::new();
          let mut buf = [0u8; 1024];
          let read = tokio::time::timeout(Duration::from_secs(10), async {
            while !String::from_utf8_lossy(&output).contains("checked") {
              match proc.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => output.extend_from_slice(&buf[..n]),
              }
            }
          })
          .await;
          let mut output = String::from_utf8_lossy(&output).into_owned();
          if read.is_err() {
            output.push_str("(timed out)");
          }
          outputs.push(output);
        }
        outputs
      });

      for proc in &procs {
        let pid = proc.pid() as i32;
        let mut status = 0;
        unsafe {
          libc::kill(-pid, libc::SIGKILL);
          libc::waitpid(pid, &mut status, 0);
        }
      }
      for output in &outputs {
        assert!(
          output.contains("checked") && !output.contains("terminal at"),
          "a task saw another terminal: {outputs:?}"
        );
      }
    }
  }

  #[test]
  fn command_runs_in_the_task_context() {
    let dir = std::env::temp_dir()
      .join(format!("dekit_spawn_command_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("marker"), "").unwrap();
    let mut spec = ProcessSpec::from_argv(Vec::new());
    spec.cwd(dir.to_string_lossy());
    spec.env("DEKIT_SET", "yes");
    spec.env_remove("HOME");
    // No reaper runs in unit tests: the test waits for its own children.
    let status = |argv: &[&str]| {
      let argv: Vec<String> = argv.iter().map(|arg| arg.to_string()).collect();
      let pid = spawn_command(&argv, &spec, Box::new(|_| {})).unwrap();
      let mut status = 0;
      unsafe { libc::waitpid(pid.as_raw_nonzero().get(), &mut status, 0) };
      libc::WEXITSTATUS(status)
    };
    // In the task's cwd and env, leading its own process group. No `--`
    // before the group: dash's kill takes it as the pid.
    let check = "[ -f marker ] && [ \"$DEKIT_SET\" = yes ] && \
                 [ -z \"${HOME+set}\" ] && kill -0 -$$";
    assert_eq!(status(&["sh", "-c", check]), 0);
    // Could not be run: 127, as in a shell.
    assert_eq!(status(&["./missing"]), 127);
    assert_eq!(status(&["dekit-no-such-program"]), 127);
    let _ = std::fs::remove_dir_all(&dir);
  }
}
