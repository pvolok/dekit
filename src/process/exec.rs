//! Replacing this process's image.

use std::ffi::{CString, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use super::unix_process::{c_ptrs, child_environ};

/// Replaces this process with `binary`, run with `args` after its path
/// and with `env` added to its environment. Returns only if that failed.
pub fn exec(
  binary: &Path,
  args: &[OsString],
  env: &[(&str, &str)],
) -> std::io::Error {
  let argv: Result<Vec<CString>, _> = std::iter::once(binary.as_os_str())
    .chain(args.iter().map(OsString::as_os_str))
    .map(|arg| CString::new(arg.as_bytes()))
    .collect();
  let env = env.iter();
  let env = env.map(|(key, value)| (key.to_string(), Some(value.to_string())));
  let (argv, vars) = match (argv, child_environ(env)) {
    (Ok(argv), Ok(vars)) => (argv, vars),
    (Err(err), _) => return err.into(),
    (_, Err(err)) => return err,
  };
  let (argv_ptrs, env_ptrs) = (c_ptrs(&argv), c_ptrs(&vars));
  // The exec resets handlers anyway, but on macOS a handled signal that
  // arrives during the exec (a child's late SIGCHLD) kills the new image
  // with SIGILL before it runs. 64 is Linux's last signal; numbers past
  // the platform's last one are refused.
  let mut saved = Vec::new();
  for sig in 1..=64 {
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    if unsafe { libc::sigaction(sig, std::ptr::null(), &mut action) } != 0 {
      continue;
    }
    if action.sa_sigaction == libc::SIG_DFL
      || action.sa_sigaction == libc::SIG_IGN
    {
      continue;
    }
    let mut default: libc::sigaction = unsafe { std::mem::zeroed() };
    default.sa_sigaction = libc::SIG_DFL;
    unsafe { libc::sigaction(sig, &default, std::ptr::null_mut()) };
    saved.push((sig, action));
  }
  unsafe {
    libc::execve(argv[0].as_ptr(), argv_ptrs.as_ptr(), env_ptrs.as_ptr())
  };
  let err = std::io::Error::last_os_error();
  for (sig, action) in &saved {
    unsafe { libc::sigaction(*sig, action, std::ptr::null_mut()) };
  }
  err
}
