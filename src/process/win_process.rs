use std::{
  env,
  ffi::c_void,
  io::{self},
  iter::once,
  mem::{size_of, zeroed},
  os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle},
  ptr::null,
};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use windows::{
  Win32::{
    Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation},
    Security::{
      DuplicateTokenEx, GetTokenInformation, SecurityImpersonation,
      TOKEN_ALL_ACCESS, TOKEN_ELEVATION, TOKEN_ELEVATION_TYPE,
      TOKEN_LINKED_TOKEN, TokenElevation, TokenElevationType,
      TokenElevationTypeLimited, TokenLinkedToken, TokenPrimary,
    },
    System::{
      Console::{
        COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON,
        ResizePseudoConsole,
      },
      Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
      JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
        TerminateJobObject,
      },
      Pipes::CreatePipe,
      RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken},
      Threading::{
        CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_SUSPENDED,
        CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, CreateProcessW,
        DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
        GetExitCodeProcess, InitializeProcThreadAttributeList,
        LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
        PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION,
        RegisterWaitForSingleObject, ResumeThread, STARTF_USESTDHANDLES,
        STARTUPINFOEXW, TerminateProcess, UnregisterWait,
        UpdateProcThreadAttribute, WT_EXECUTEONLYONCE,
      },
    },
  },
  core::{PCWSTR, PWSTR},
};

use crate::{
  error::ResultLogger,
  kernel::task::TaskId,
  process::{process::Process, process_spec::SessionToken},
  term::Winsize,
};

use super::process_spec::ProcessSpec;

const SIGKILL: i32 = 9;

pub struct WinProcess {
  pub pid: i32,
  reader: tokio::fs::File,
  writer: tokio::fs::File,
  /// Invalid for `pty: false`.
  conpty: HPCON,
  process_handle: OwnedHandle,
  /// The task's process tree: a group kill ends all of it, and closing
  /// the handle (the task is gone) ends whatever is left.
  job: Option<OwnedHandle>,
  wait_handle: HANDLE,
}
unsafe impl Send for WinProcess {}

type OnWaitReturned = Box<dyn Fn(Option<i32>) + Send + Sync>;

/// One anonymous pipe; neither end inheritable.
fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
  let mut read = HANDLE::default();
  let mut write = HANDLE::default();
  unsafe { CreatePipe(&mut read, &mut write, None, 0)? };
  Ok(unsafe {
    (
      OwnedHandle::from_raw_handle(read.0),
      OwnedHandle::from_raw_handle(write.0),
    )
  })
}

fn inheritable(handle: &OwnedHandle) -> io::Result<()> {
  unsafe {
    SetHandleInformation(
      HANDLE(handle.as_raw_handle()),
      HANDLE_FLAG_INHERIT.0,
      HANDLE_FLAG_INHERIT,
    )?
  };
  Ok(())
}

/// The primary token of the user signed in at the console, standard or
/// elevated. Needs SeTcbPrivilege: a runner running as SYSTEM.
fn session_token(kind: SessionToken) -> io::Result<OwnedHandle> {
  const ERROR_NO_TOKEN: u32 = 1008;
  const ERROR_PRIVILEGE_NOT_HELD: u32 = 1314;
  let not_signed_in = || {
    io::Error::new(
      io::ErrorKind::NotFound,
      "nobody is signed in at the console: 'session' needs a signed-in user",
    )
  };
  unsafe {
    let session = WTSGetActiveConsoleSessionId();
    if session == u32::MAX {
      return Err(not_signed_in());
    }
    let mut user = HANDLE::default();
    if let Err(err) = WTSQueryUserToken(session, &mut user) {
      return Err(match err.code().0 as u32 & 0xffff {
        ERROR_NO_TOKEN => not_signed_in(),
        ERROR_PRIVILEGE_NOT_HELD => io::Error::new(
          io::ErrorKind::PermissionDenied,
          "'session' needs a runner running as SYSTEM",
        ),
        _ => win32_error(err),
      });
    }
    let user = OwnedHandle::from_raw_handle(user.0);
    let info = |class, out: *mut c_void, size: usize| {
      let mut len = 0u32;
      GetTokenInformation(
        HANDLE(user.as_raw_handle()),
        class,
        Some(out),
        size as u32,
        &mut len,
      )
    };
    let token = match kind {
      SessionToken::User => user,
      SessionToken::Admin => {
        let mut kind = TOKEN_ELEVATION_TYPE::default();
        info(
          TokenElevationType,
          &mut kind as *mut _ as *mut c_void,
          size_of::<TOKEN_ELEVATION_TYPE>(),
        )?;
        if kind == TokenElevationTypeLimited {
          // UAC split the admin's token: the elevated half is linked.
          let mut linked = TOKEN_LINKED_TOKEN::default();
          info(
            TokenLinkedToken,
            &mut linked as *mut _ as *mut c_void,
            size_of::<TOKEN_LINKED_TOKEN>(),
          )?;
          OwnedHandle::from_raw_handle(linked.LinkedToken.0)
        } else {
          // No split: elevated already (UAC off), or not an admin.
          let mut elevation = TOKEN_ELEVATION::default();
          info(
            TokenElevation,
            &mut elevation as *mut _ as *mut c_void,
            size_of::<TOKEN_ELEVATION>(),
          )?;
          if elevation.TokenIsElevated == 0 {
            return Err(io::Error::new(
              io::ErrorKind::PermissionDenied,
              "'session: admin': the signed-in user is not an administrator",
            ));
          }
          user
        }
      }
    };
    let mut primary = HANDLE::default();
    DuplicateTokenEx(
      HANDLE(token.as_raw_handle()),
      TOKEN_ALL_ACCESS,
      None,
      SecurityImpersonation,
      TokenPrimary,
      &mut primary,
    )?;
    Ok(OwnedHandle::from_raw_handle(primary.0))
  }
}

/// The default environment of the token's user (their profile's
/// variables, none of the runner's).
fn user_environment(token: &OwnedHandle) -> io::Result<Vec<(String, String)>> {
  unsafe {
    let mut block: *mut c_void = std::ptr::null_mut();
    CreateEnvironmentBlock(
      &mut block,
      Some(HANDLE(token.as_raw_handle())),
      false,
    )?;
    let mut vars = Vec::new();
    let mut p = block as *const u16;
    loop {
      let mut len = 0;
      while *p.add(len) != 0 {
        len += 1;
      }
      if len == 0 {
        break;
      }
      let entry = String::from_utf16_lossy(std::slice::from_raw_parts(p, len));
      // Skip the first character: `=C:=C:\dir` entries start with `=`.
      if let Some(eq) = entry.char_indices().skip(1).find(|&(_, c)| c == '=') {
        vars.push((entry[..eq.0].to_string(), entry[eq.0 + 1..].to_string()));
      }
      p = p.add(len + 1);
    }
    DestroyEnvironmentBlock(block).log_ignore();
    Ok(vars)
  }
}

/// A Job Object that kills its processes when its last handle closes.
fn kill_on_close_job() -> io::Result<OwnedHandle> {
  unsafe {
    let job = CreateJobObjectW(None, PCWSTR::null())?;
    let job = OwnedHandle::from_raw_handle(job.0);
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags =
      JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    SetInformationJobObject(
      HANDLE(job.as_raw_handle()),
      JobObjectExtendedLimitInformation,
      &limits as *const _ as *const c_void,
      size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
    )?;
    Ok(job)
  }
}

impl WinProcess {
  pub fn spawn(
    _id: TaskId,
    spec: &ProcessSpec,
    size: Winsize,
    on_wait_returned: OnWaitReturned,
  ) -> io::Result<Self> {
    if spec.user.is_some() {
      return Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "'user' is not supported on Windows yet; 'session' runs a program \
         as the signed-in user",
      ));
    }
    let token = spec.session.map(session_token).transpose()?;
    unsafe {
      let mut startup_info_ex: STARTUPINFOEXW = zeroed();
      startup_info_ex.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
      // Prevent CreateProcessW from retaining the parent's console handles.
      // ConPTY supplies the child's real standard handles during attachment;
      // without one, the pipes below are the child's.
      startup_info_ex.StartupInfo.dwFlags |= STARTF_USESTDHANDLES;

      let mut attr_list_size: usize = 0;
      // Note: This initial call will return an error by design. This is
      // expected behavior.
      // https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-initializeprocthreadattributelist#remarks
      let _: Result<(), windows::core::Error> =
        InitializeProcThreadAttributeList(None, 1, None, &mut attr_list_size);

      let mut attr_list: Vec<u8> = vec![0; attr_list_size];
      startup_info_ex.lpAttributeList =
        LPPROC_THREAD_ATTRIBUTE_LIST(attr_list.as_mut_ptr() as _);

      InitializeProcThreadAttributeList(
        Some(startup_info_ex.lpAttributeList),
        1,
        None,
        &mut attr_list_size,
      )?;
      struct AttrList(LPPROC_THREAD_ATTRIBUTE_LIST);
      impl Drop for AttrList {
        fn drop(&mut self) {
          unsafe { DeleteProcThreadAttributeList(self.0) };
        }
      }
      let _attr_guard = AttrList(startup_info_ex.lpAttributeList);

      // Until the process is running, a failure must close the pseudo
      // console: each one left open keeps a conhost.exe alive.
      struct CloseOnError(HPCON);
      impl Drop for CloseOnError {
        fn drop(&mut self) {
          if !self.0.is_invalid() {
            unsafe { ClosePseudoConsole(self.0) };
          }
        }
      }
      let mut conpty_guard = CloseOnError(HPCON::default());
      // The child's ends: kept until it is running (ConPTY's must outlive
      // the attachment), then closed so that EOF means the child is done.
      let child_ends: Vec<OwnedHandle>;
      let host_read: OwnedHandle;
      let host_write: OwnedHandle;
      // Only for pipes: the handles the child inherits, and nothing else.
      let mut inherit_list: Vec<HANDLE> = Vec::new();
      let mut flags = EXTENDED_STARTUPINFO_PRESENT
        | CREATE_UNICODE_ENVIRONMENT
        | CREATE_SUSPENDED;

      if spec.pty {
        // ConPTY consumes synchronous pipe handles. Tokio's file adapter
        // keeps the host-facing synchronous ends off the async runtime's
        // worker.
        let (conpty_input, write) = pipe()?;
        let (read, conpty_output) = pipe()?;
        let coord = COORD {
          X: size.x as i16,
          Y: size.y as i16,
        };
        let conpty = CreatePseudoConsole(
          coord,
          HANDLE(conpty_input.as_raw_handle()),
          HANDLE(conpty_output.as_raw_handle()),
          0,
        )?;
        conpty_guard.0 = conpty;
        UpdateProcThreadAttribute(
          startup_info_ex.lpAttributeList,
          0,
          PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
          Some(conpty.0 as _),
          size_of::<HPCON>(),
          None,
          None,
        )?;
        child_ends = vec![conpty_input, conpty_output];
        host_read = read;
        host_write = write;
      } else {
        // stdout and stderr share one pipe, as on a terminal.
        let (child_stdin, write) = pipe()?;
        let (read, child_stdout) = pipe()?;
        inheritable(&child_stdin)?;
        inheritable(&child_stdout)?;
        let info = &mut startup_info_ex.StartupInfo;
        info.hStdInput = HANDLE(child_stdin.as_raw_handle());
        info.hStdOutput = HANDLE(child_stdout.as_raw_handle());
        info.hStdError = HANDLE(child_stdout.as_raw_handle());
        inherit_list = vec![info.hStdInput, info.hStdOutput];
        UpdateProcThreadAttribute(
          startup_info_ex.lpAttributeList,
          0,
          PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
          Some(inherit_list.as_ptr() as _),
          inherit_list.len() * size_of::<HANDLE>(),
          None,
          None,
        )?;
        // A console of its own that no one sees, and a process group of
        // its own for a later CTRL_BREAK.
        flags |= CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
        child_ends = vec![child_stdin, child_stdout];
        host_read = read;
        host_write = write;
      }

      // Build environment block. A session task starts from its user's
      // own environment, not the runner's. Names are case-insensitive on
      // Windows: a setting replaces the inherited spelling, whatever its
      // case, and the block is sorted without case, as CreateProcess wants.
      let base = match &token {
        Some(token) => user_environment(token)?,
        None => env::vars().collect(),
      };
      let mut env_map: std::collections::HashMap<String, String> =
        base.into_iter().collect();
      for (key, value) in spec.child_env() {
        env_map.retain(|k, _| !k.eq_ignore_ascii_case(&key));
        if let Some(value) = value {
          env_map.insert(key, value);
        }
      }
      let mut env_block: Vec<u16> = Vec::new();
      let mut env_pairs: Vec<(&String, &String)> = env_map.iter().collect();
      env_pairs.sort_by_key(|pair| pair.0.to_uppercase());
      for (key, value) in env_pairs {
        env_block.extend(key.encode_utf16());
        env_block.push('=' as u16);
        env_block.extend(value.encode_utf16());
        env_block.push(0);
      }
      env_block.push(0);
      let env_block_ptr = Some(env_block.as_mut_ptr() as *const c_void);

      // Build command line
      fn quote_arg(arg: &str) -> String {
        if !arg.chars().any(|c| c == ' ' || c == '\t' || c == '"') {
          arg.to_string()
        } else {
          let mut s = String::new();
          s.push('"');
          for c in arg.chars() {
            if c == '"' {
              s.push('\\');
            }
            s.push(c);
          }
          s.push('"');
          s
        }
      }
      let mut cmdline = quote_arg(&spec.prog);
      for arg in &spec.args {
        cmdline.push(' ');
        cmdline.push_str(&quote_arg(arg));
      }
      let mut cmdline_wide: Vec<u16> =
        cmdline.encode_utf16().chain(once(0)).collect();

      // CWD
      let cwd = spec.get_cwd().as_ref();
      let cwd_wide =
        cwd.map(|s| s.encode_utf16().chain(once(0)).collect::<Vec<u16>>());
      let cwd_ptr = cwd_wide.as_ref().map_or(null(), |v| v.as_ptr());

      let mut desktop: Vec<u16> =
        "winsta0\\default".encode_utf16().chain(once(0)).collect();
      let mut process_info: PROCESS_INFORMATION = zeroed();
      let inherit = !inherit_list.is_empty();
      match &token {
        Some(token) => {
          // The user's desktop, not the runner's (session 0 has none).
          startup_info_ex.StartupInfo.lpDesktop = PWSTR(desktop.as_mut_ptr());
          CreateProcessAsUserW(
            Some(HANDLE(token.as_raw_handle())),
            PCWSTR::null(),
            Some(PWSTR(cmdline_wide.as_mut_ptr())),
            None,
            None,
            inherit,
            flags,
            env_block_ptr,
            PCWSTR::from_raw(cwd_ptr),
            &startup_info_ex.StartupInfo,
            &mut process_info,
          )
        }
        None => CreateProcessW(
          None,
          Some(PWSTR(cmdline_wide.as_mut_ptr())),
          None,
          None,
          inherit,
          flags,
          env_block_ptr,
          PCWSTR::from_raw(cwd_ptr),
          &startup_info_ex.StartupInfo,
          &mut process_info,
        ),
      }
      .map_err(win32_error)?;
      let process_handle =
        OwnedHandle::from_raw_handle(process_info.hProcess.0);
      let thread = OwnedHandle::from_raw_handle(process_info.hThread.0);
      let pid = process_info.dwProcessId as i32;

      // Into its job before it runs a single instruction, so that nothing
      // it starts escapes the job. A runner whose own job forbids this
      // still runs the task, without the tree kill.
      let job = match kill_on_close_job().and_then(|job| {
        AssignProcessToJobObject(
          HANDLE(job.as_raw_handle()),
          HANDLE(process_handle.as_raw_handle()),
        )?;
        Ok(job)
      }) {
        Ok(job) => Some(job),
        Err(err) => {
          log::warn!("task process {pid}: no job object: {err}");
          None
        }
      };
      ResumeThread(HANDLE(thread.as_raw_handle()));
      drop(thread);
      // Keep the ConPTY-facing pipe handles alive until the client has been
      // attached. Closing them earlier can tear down conhost before it has
      // processed PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE.
      drop(child_ends);

      struct WaitContext {
        callback: OnWaitReturned,
        process_handle: HANDLE,
      }
      unsafe extern "system" fn wait_callback(
        context: *mut std::ffi::c_void,
        _: bool,
      ) {
        let context = unsafe { Box::from_raw(context.cast::<WaitContext>()) };
        let mut exit_code = 0;
        let exit_code = if unsafe {
          GetExitCodeProcess(context.process_handle, &mut exit_code)
        }
        .is_ok()
        {
          Some(exit_code as i32)
        } else {
          None
        };
        (context.callback)(exit_code);
      }

      let mut wait_handle = HANDLE::default();
      RegisterWaitForSingleObject(
        &mut wait_handle,
        HANDLE(process_handle.as_raw_handle()),
        Some(wait_callback),
        Some(Box::into_raw(Box::new(WaitContext {
          callback: on_wait_returned,
          process_handle: HANDLE(process_handle.as_raw_handle()),
        })) as _),
        u32::MAX,
        WT_EXECUTEONLYONCE,
      )?;

      let reader = tokio::fs::File::from_std(std::fs::File::from_raw_handle(
        host_read.into_raw_handle(),
      ));
      let writer = tokio::fs::File::from_std(std::fs::File::from_raw_handle(
        host_write.into_raw_handle(),
      ));

      let conpty = conpty_guard.0;
      conpty_guard.0 = HPCON::default();
      Ok(WinProcess {
        pid,
        reader,
        writer,
        conpty,
        process_handle,
        job,
        wait_handle,
      })
    }
  }

  fn terminate(&mut self, group: bool) -> io::Result<()> {
    unsafe {
      match &self.job {
        Some(job) if group => {
          TerminateJobObject(HANDLE(job.as_raw_handle()), 1)?
        }
        _ => TerminateProcess(HANDLE(self.process_handle.as_raw_handle()), 1)?,
      }
    }
    Ok(())
  }
}

/// The Win32 error inside an HRESULT, so that its kind is known
/// (`NotFound` for a missing program) and it reads as `os error 2`.
fn win32_error(err: windows::core::Error) -> io::Error {
  let hresult = err.code().0 as u32;
  if hresult >> 16 == 0x8007 {
    io::Error::from_raw_os_error((hresult & 0xffff) as i32)
  } else {
    err.into()
  }
}

impl Process for WinProcess {
  fn on_exited(&mut self) {
    unsafe {
      if self.conpty.is_invalid() {
        // Pipes: no console closes to end the rest of the tree and let
        // the output reach EOF; ending the job does, as a terminal's
        // hangup would.
        if let Some(job) = &self.job {
          TerminateJobObject(HANDLE(job.as_raw_handle()), 1).log_ignore();
        }
      } else {
        ClosePseudoConsole(self.conpty);
      }
      self.conpty = HPCON::default();

      UnregisterWait(self.wait_handle).log_ignore();
      self.wait_handle = HANDLE::default();
    };
  }

  fn pid(&self) -> u32 {
    self.pid as u32
  }

  async fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
    let count = self.reader.read(buf).await?;
    Ok(count)
  }

  async fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
    self.writer.write(buf).await
  }

  async fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
    self.writer.write_all(buf).await
  }

  fn send_signal(&mut self, sig: i32, group: bool) -> io::Result<()> {
    if sig == SIGKILL {
      self.terminate(group)?;
    } else {
      // Only SIGKILL is supported on Windows
    }
    Ok(())
  }

  async fn kill(&mut self, group: bool) -> io::Result<()> {
    self.send_signal(SIGKILL, group)
  }

  fn resize(&mut self, size: Winsize) -> io::Result<()> {
    if self.conpty.is_invalid() {
      return Ok(());
    }
    unsafe {
      ResizePseudoConsole(
        self.conpty,
        COORD {
          X: size.x as i16,
          Y: size.y as i16,
        },
      )?
    };
    Ok(())
  }
}

impl Drop for WinProcess {
  fn drop(&mut self) {
    unsafe {
      if !self.conpty.is_invalid() {
        log::warn!("`self.conpty` is still open in `WinProcess::drop()`.");
        ClosePseudoConsole(self.conpty);
      }
      if !self.wait_handle.is_invalid() {
        log::warn!("`self.wait_handle` is still open in `WinProcess::drop()`.");
        UnregisterWait(self.wait_handle).log_ignore();
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use std::sync::atomic::{AtomicUsize, Ordering};

  use tokio::sync::mpsc::unbounded_channel;

  use super::*;

  #[tokio::test]
  async fn reads_output_from_conpty() {
    static NEXT_ID: AtomicUsize = AtomicUsize::new(10_000);
    let id = TaskId(NEXT_ID.fetch_add(1, Ordering::Relaxed));
    let spec = ProcessSpec::from_argv(vec![
      "cmd.exe".to_string(),
      "/d".to_string(),
      "/c".to_string(),
      "echo DEKIT_CONPTY_PROBE".to_string(),
    ]);
    let (exit_tx, mut exit_rx) = unbounded_channel();
    let mut process = WinProcess::spawn(
      id,
      &spec,
      Winsize {
        x: 80,
        y: 24,
        x_px: 0,
        y_px: 0,
      },
      Box::new(move |code| {
        let _ = exit_tx.send(code);
      }),
    )
    .unwrap();

    let output =
      tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut output = Vec::new();
        let mut buf = [0; 4096];
        loop {
          let n = process.read(&mut buf).await.unwrap();
          if n == 0 {
            break output;
          }
          output.extend_from_slice(&buf[..n]);
          if output
            .windows(b"DEKIT_CONPTY_PROBE".len())
            .any(|window| window == b"DEKIT_CONPTY_PROBE")
          {
            break output;
          }
        }
      })
      .await
      .expect("timed out waiting for ConPTY output");

    assert!(
      output
        .windows(b"DEKIT_CONPTY_PROBE".len())
        .any(|window| window == b"DEKIT_CONPTY_PROBE"),
      "ConPTY output was: {:?}",
      String::from_utf8_lossy(&output)
    );
    let code =
      tokio::time::timeout(std::time::Duration::from_secs(5), exit_rx.recv())
        .await
        .expect("timed out waiting for child exit");
    assert_eq!(code, Some(Some(0)));
    process.on_exited();
  }

  fn size() -> Winsize {
    Winsize {
      x: 80,
      y: 24,
      x_px: 0,
      y_px: 0,
    }
  }

  /// Reads until EOF or `deadline`; `None` if it did not end.
  async fn read_to_eof(
    process: &mut WinProcess,
    deadline: std::time::Duration,
  ) -> Option<Vec<u8>> {
    tokio::time::timeout(deadline, async {
      let mut output = Vec::new();
      let mut buf = [0; 4096];
      loop {
        match process.read(&mut buf).await {
          Ok(0) | Err(_) => break output,
          Ok(n) => output.extend_from_slice(&buf[..n]),
        }
      }
    })
    .await
    .ok()
  }

  // `pty: false`: the bytes as the program wrote them, stderr included,
  // with no terminal drawing around them.
  #[tokio::test]
  async fn pipes_carry_the_programs_own_bytes() {
    let mut spec = ProcessSpec::from_argv(vec![
      "cmd.exe".into(),
      "/d".into(),
      "/c".into(),
      "echo out& echo err 1>&2".into(),
    ]);
    spec.pty = false;
    let mut process =
      WinProcess::spawn(TaskId(10_100), &spec, size(), Box::new(|_| {}))
        .unwrap();
    let output = read_to_eof(&mut process, std::time::Duration::from_secs(5))
      .await
      .expect("no EOF: the pipe stayed open");
    assert_eq!(String::from_utf8_lossy(&output), "out\r\nerr \r\n");
    process.on_exited();
  }

  // A group kill ends the tree: the grandchild that holds the output pipe
  // dies too, so the read reaches EOF.
  #[tokio::test]
  async fn group_kill_ends_the_whole_tree() {
    let mut spec = ProcessSpec::from_argv(vec![
      "cmd.exe".into(),
      "/d".into(),
      "/c".into(),
      "start /b ping -n 100 127.0.0.1 >nul & echo started& ping -n 100 127.0.0.1 >nul"
        .into(),
    ]);
    spec.pty = false;
    let mut process =
      WinProcess::spawn(TaskId(10_101), &spec, size(), Box::new(|_| {}))
        .unwrap();
    let mut buf = [0; 64];
    let n = tokio::time::timeout(
      std::time::Duration::from_secs(5),
      process.read(&mut buf),
    )
    .await
    .expect("no output")
    .unwrap();
    assert!(n > 0);
    process.kill(true).await.unwrap();
    assert!(
      read_to_eof(&mut process, std::time::Duration::from_secs(5))
        .await
        .is_some(),
      "a process of the tree kept the pipe open"
    );
    process.on_exited();
  }

  #[test]
  fn user_is_refused_on_windows() {
    let mut spec = ProcessSpec::from_argv(vec!["cmd.exe".into()]);
    spec.user = Some("someone".into());
    let err =
      WinProcess::spawn(TaskId(10_102), &spec, size(), Box::new(|_| {}))
        .err()
        .expect("user: must be refused");
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
  }
}
