use std::{
  env,
  ffi::c_void,
  io::{self, Write as _},
  iter::once,
  mem::{size_of, zeroed},
  os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle},
  path::{Path, PathBuf},
  ptr::null,
  time::{Duration, Instant},
};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use windows::{
  Win32::{
    Foundation::{
      HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_TIMEOUT,
    },
    Security::{
      DuplicateTokenEx, GetTokenInformation, SecurityImpersonation,
      TOKEN_ALL_ACCESS, TOKEN_ELEVATION, TOKEN_ELEVATION_TYPE,
      TOKEN_LINKED_TOKEN, TokenElevation, TokenElevationType,
      TokenElevationTypeLimited, TokenLinkedToken, TokenPrimary,
    },
    System::{
      Console::{
        COORD, CTRL_BREAK_EVENT, CTRL_C_EVENT, ClosePseudoConsole,
        CreatePseudoConsole, HPCON, ResizePseudoConsole, SetConsoleCtrlHandler,
      },
      Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW,
        Process32NextW, TH32CS_SNAPPROCESS,
      },
      Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
      JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW,
        JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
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
        UpdateProcThreadAttribute, WT_EXECUTEONLYONCE, WaitForSingleObject,
      },
    },
  },
  core::{PCWSTR, PWSTR},
};

use crate::{
  error::ResultLogger,
  kernel::task::TaskId,
  process::{
    process::{Io, Process},
    process_spec::SessionToken,
  },
  term::Winsize,
};

use super::process_spec::ProcessSpec;
use super::win_cmdline::{find_program, launch};

const SIGKILL: i32 = 9;
/// The exit code of a console program ended by Ctrl-C.
const STATUS_CONTROL_C_EXIT: u32 = 0xC000_013A;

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
  /// The program is a batch file run by `cmd`.
  batch: bool,
  /// The host's end of the child's input, for a Ctrl-C sent off the
  /// task's loop.
  input: OwnedHandle,
  started: Instant,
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
/// A process in it may still start one outside it, but only by asking
/// (`CREATE_BREAKAWAY_FROM_JOB`): a dekit runner started by a task does,
/// as it must outlive the task.
fn kill_on_close_job() -> io::Result<OwnedHandle> {
  unsafe {
    let job = CreateJobObjectW(None, PCWSTR::null())?;
    let job = OwnedHandle::from_raw_handle(job.0);
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags =
      JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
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

      // The program, found by the task's cwd and PATH.
      let cwd = spec.get_cwd().as_ref();
      let search_dir = match cwd {
        Some(cwd) => PathBuf::from(cwd),
        None => env::current_dir()?,
      };
      let env_var = |name: &str| {
        env_map
          .iter()
          .find(|(k, _)| k.eq_ignore_ascii_case(name))
          .map(|(_, v)| v.as_str())
      };
      let app = find_program(
        &spec.prog,
        &search_dir,
        env_var("PATH"),
        env_var("PATHEXT"),
      )?;
      let launch = launch(app, &spec.args, &cmd_exe())?;
      let batch = launch.batch;
      let app_wide: Vec<u16> = launch
        .app
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(once(0))
        .collect();
      let mut cmdline_wide: Vec<u16> =
        launch.cmdline.encode_utf16().chain(once(0)).collect();

      let cwd_wide =
        cwd.map(|s| s.encode_utf16().chain(once(0)).collect::<Vec<u16>>());
      let cwd_ptr = cwd_wide.as_ref().map_or(null(), |v| v.as_ptr());

      let_children_see_ctrl_c();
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
            PCWSTR::from_raw(app_wide.as_ptr()),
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
          PCWSTR::from_raw(app_wide.as_ptr()),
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
      let input = host_write.try_clone()?;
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
        batch,
        input,
        started: Instant::now(),
        wait_handle,
      })
    }
  }

  /// Ctrl-C, as typed: the console sends it to every process attached,
  /// the whole tree. Then, for a batch file, `cmd` is ended once it is
  /// alone, not left waiting at "Terminate batch job (Y/N)?". On pipes
  /// there is no console to type into: the tree is ended.
  pub fn interrupt(&mut self) -> io::Result<()> {
    if self.conpty.is_invalid() {
      return self.terminate(true);
    }
    let mut input = std::fs::File::from(self.input.try_clone()?);
    let wait = MIN_AGE_FOR_CTRL_C.saturating_sub(self.started.elapsed());
    let cmd = match self.batch {
      true => Some(self.process_handle.try_clone()?),
      false => None,
    };
    let pid = self.pid as u32;
    std::thread::spawn(move || {
      std::thread::sleep(wait);
      input.write_all(b"\x03").log_ignore();
      if let Some(cmd) = cmd {
        end_lone_cmd(&cmd, pid);
      }
    });
    Ok(())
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

/// An MSYS program misses a Ctrl-C in its first few dozen milliseconds.
const MIN_AGE_FOR_CTRL_C: Duration = Duration::from_millis(300);

/// Ends `cmd` once it has no children left, or returns when it exits. Its
/// own children, not the job's count: a helper the batch file left running
/// detached never sees the Ctrl-C. `cmd` prints its "(Y/N)?" the moment its
/// child exits, before this can act; what this saves is the wait.
fn end_lone_cmd(cmd: &OwnedHandle, pid: u32) {
  let cmd = HANDLE(cmd.as_raw_handle());
  while unsafe { WaitForSingleObject(cmd, 50) } == WAIT_TIMEOUT {
    match has_children(pid) {
      Ok(true) => {}
      Ok(false) => {
        unsafe { TerminateProcess(cmd, STATUS_CONTROL_C_EXIT) }.log_ignore();
        return;
      }
      Err(err) => {
        log::warn!("Cannot list the processes `cmd` started: {err}");
        return;
      }
    }
  }
}

fn has_children(pid: u32) -> windows::core::Result<bool> {
  unsafe {
    let owned = OwnedHandle::from_raw_handle(
      CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?.0,
    );
    let snapshot = HANDLE(owned.as_raw_handle());
    let mut entry = PROCESSENTRY32W {
      dwSize: size_of::<PROCESSENTRY32W>() as u32,
      ..Default::default()
    };
    let mut found = Process32FirstW(snapshot, &mut entry);
    while found.is_ok() {
      if entry.th32ParentProcessID == pid {
        return Ok(true);
      }
      found = Process32NextW(snapshot, &mut entry);
    }
    Ok(false)
  }
}

/// Children inherit "ignore Ctrl-C", which the runner has from
/// CREATE_NEW_PROCESS_GROUP: a task would never see a Ctrl-C, typed or
/// sent to stop it. Cleared once; dekit itself still ignores it through a
/// handler, which is not inherited.
fn let_children_see_ctrl_c() {
  static ONCE: std::sync::Once = std::sync::Once::new();
  unsafe extern "system" fn ignore_ctrl_c(ctrl: u32) -> windows::core::BOOL {
    (ctrl == CTRL_C_EVENT || ctrl == CTRL_BREAK_EVENT).into()
  }
  ONCE.call_once(|| unsafe {
    SetConsoleCtrlHandler(Some(ignore_ctrl_c), true).log_ignore();
    SetConsoleCtrlHandler(None, false).log_ignore();
  });
}

/// `cmd.exe` in the system directory, for batch files.
fn cmd_exe() -> PathBuf {
  let root = env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
  Path::new(&root).join("System32").join("cmd.exe")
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

  async fn io(&mut self, output: Option<&mut [u8]>, input: &[u8]) -> Io {
    let (reader, writer) = (&mut self.reader, &mut self.writer);
    let read = async {
      match output {
        Some(buf) => reader.read(buf).await,
        None => std::future::pending().await,
      }
    };
    tokio::select! {
      read = read => Io::Read(read),
      written = writer.write(input), if !input.is_empty() => {
        Io::Written(written)
      }
    }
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

  use tokio::sync::mpsc::UnboundedReceiver;
  use windows::Win32::System::JobObjects::{
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JobObjectBasicAccountingInformation, QueryInformationJobObject,
  };

  const WAIT: Duration = Duration::from_secs(5);

  struct TempDir(PathBuf);
  impl TempDir {
    fn new(name: &str) -> Self {
      let dir = env::temp_dir()
        .join(format!("dekit_winproc_{name}_{}", std::process::id()));
      let _ = std::fs::remove_dir_all(&dir);
      std::fs::create_dir_all(&dir).unwrap();
      TempDir(dir)
    }
    fn file(&self, rel: &str, text: &str) -> PathBuf {
      let file = self.0.join(rel);
      std::fs::create_dir_all(file.parent().unwrap()).unwrap();
      std::fs::write(&file, text).unwrap();
      file
    }
  }
  impl Drop for TempDir {
    fn drop(&mut self) {
      let _ = std::fs::remove_dir_all(&self.0);
    }
  }

  fn spec(argv: &[&str]) -> ProcessSpec {
    ProcessSpec::from_argv(argv.iter().map(|a| a.to_string()).collect())
  }

  fn spawn(spec: &ProcessSpec) -> (WinProcess, UnboundedReceiver<Option<i32>>) {
    static NEXT_ID: AtomicUsize = AtomicUsize::new(20_000);
    let id = TaskId(NEXT_ID.fetch_add(1, Ordering::Relaxed));
    let (exit_tx, exit_rx) = unbounded_channel();
    let size = Winsize {
      x: 120,
      y: 30,
      x_px: 0,
      y_px: 0,
    };
    let process = WinProcess::spawn(
      id,
      spec,
      size,
      Box::new(move |code| {
        let _ = exit_tx.send(code);
      }),
    )
    .unwrap();
    (process, exit_rx)
  }

  /// The exit code, and the output read meanwhile: an undrained console
  /// blocks its programs.
  async fn wait_exit(
    process: &mut WinProcess,
    exits: &mut UnboundedReceiver<Option<i32>>,
  ) -> (Option<i32>, String) {
    let mut output = Vec::new();
    let mut buf = [0; 4096];
    let mut eof = false;
    let code = tokio::time::timeout(WAIT, async {
      loop {
        tokio::select! {
          code = exits.recv() => break code.flatten(),
          n = process.read(&mut buf), if !eof => match n {
            Ok(0) | Err(_) => eof = true,
            Ok(n) => output.extend_from_slice(&buf[..n]),
          },
        }
      }
    })
    .await;
    let output = String::from_utf8_lossy(&output).into_owned();
    let Ok(code) = code else {
      panic!("timed out waiting for the exit; output: {output:?}");
    };
    process.on_exited();
    (code, output)
  }

  fn active_processes(process: &WinProcess) -> u32 {
    let job = process.job.as_ref().expect("no job");
    let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
    unsafe {
      QueryInformationJobObject(
        Some(HANDLE(job.as_raw_handle())),
        JobObjectBasicAccountingInformation,
        (&raw mut info).cast(),
        size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
        None,
      )
      .unwrap();
    }
    info.ActiveProcesses
  }

  /// Waits, reading output, until the job holds `n` processes.
  async fn wait_active(process: &mut WinProcess, n: u32) {
    let mut buf = [0; 4096];
    tokio::time::timeout(WAIT, async {
      while active_processes(process) != n {
        let _ = tokio::time::timeout(
          Duration::from_millis(20),
          process.read(&mut buf),
        )
        .await;
      }
    })
    .await
    .unwrap_or_else(|_| {
      panic!("job has {} processes, not {n}", active_processes(process))
    });
  }

  #[tokio::test]
  async fn batch_file_on_the_task_path_gets_its_args_as_typed() {
    let dir = TempDir::new("batch");
    dir.file(
      "dekit-echo.cmd",
      // `%3` keeps its quotes, or the script's own echo would split it.
      "@echo off\r\necho ARGS[%~1][%~2][%3]\r\n",
    );
    let mut spec = spec(&["dekit-echo", "a b", "%PATH%", "x&echo PWNED"]);
    spec.env("PATH", dir.0.to_string_lossy());
    let (mut process, mut exits) = spawn(&spec);
    let (code, output) = wait_exit(&mut process, &mut exits).await;
    assert_eq!(code, Some(0), "{output}");
    assert!(
      output.contains(r#"ARGS[a b][%PATH%]["x&echo PWNED"]"#),
      "{output:?}"
    );
  }

  #[tokio::test]
  async fn relative_program_is_found_from_the_task_cwd() {
    let dir = TempDir::new("relative");
    dir.file(r"bin\hi.bat", "@echo HI_FROM_BIN\r\n");
    let mut spec = spec(&["./bin/hi.bat"]);
    spec.cwd(dir.0.to_string_lossy());
    let (mut process, mut exits) = spawn(&spec);
    let (code, output) = wait_exit(&mut process, &mut exits).await;
    assert_eq!(code, Some(0), "{output}");
    assert!(output.contains("HI_FROM_BIN"), "{output:?}");
  }

  #[tokio::test]
  async fn kill_ends_the_whole_tree_or_just_the_process() {
    let argv = ["cmd.exe", "/d", "/c", "ping -n 60 127.0.0.1 >nul"];
    let (mut process, mut exits) = spawn(&spec(&argv));
    wait_active(&mut process, 2).await;
    process.kill(true).await.unwrap();
    wait_exit(&mut process, &mut exits).await;
    wait_active(&mut process, 0).await;

    // Without `group` the child is left running.
    let (mut process, mut exits) = spawn(&spec(&argv));
    wait_active(&mut process, 2).await;
    process.kill(false).await.unwrap();
    let job = process.job.as_ref().unwrap().try_clone().unwrap();
    let mut buf = [0; 4096];
    tokio::time::timeout(WAIT, exits.recv()).await.unwrap();
    while let Ok(Ok(n)) =
      tokio::time::timeout(Duration::from_millis(200), process.read(&mut buf))
        .await
    {
      if n == 0 {
        break;
      }
    }
    assert_eq!(active_processes(&process), 1);
    unsafe { TerminateJobObject(HANDLE(job.as_raw_handle()), 1).unwrap() };
    process.on_exited();
  }

  #[tokio::test]
  async fn interrupt_stops_a_program() {
    let (mut process, mut exits) =
      spawn(&spec(&["ping", "-n", "60", "127.0.0.1"]));
    process.interrupt().unwrap();
    let (code, output) = wait_exit(&mut process, &mut exits).await;
    assert_ne!(code, Some(0), "{output}");
  }

  #[tokio::test]
  async fn interrupt_stops_a_batch_file_without_waiting_at_its_prompt() {
    let dir = TempDir::new("interrupt");
    let script = dir.file(
      "slow.cmd",
      "@ping -n 60 127.0.0.1 >nul\r\n@echo AFTER_PING\r\n",
    );
    let (mut process, mut exits) = spawn(&spec(&[&script.to_string_lossy()]));
    wait_active(&mut process, 2).await;
    process.interrupt().unwrap();
    let (code, output) = wait_exit(&mut process, &mut exits).await;
    assert_eq!(code, Some(STATUS_CONTROL_C_EXIT as i32), "{output}");
    assert!(!output.contains("AFTER_PING"), "{output:?}");
  }

  /// Output until `needle` shows.
  async fn read_until(process: &mut WinProcess, needle: &str) {
    let mut output = Vec::new();
    let mut buf = [0; 4096];
    tokio::time::timeout(WAIT, async {
      while !String::from_utf8_lossy(&output).contains(needle) {
        let n = process.read(&mut buf).await.unwrap();
        assert_ne!(n, 0, "EOF before {needle}");
        output.extend_from_slice(&buf[..n]);
      }
    })
    .await
    .unwrap_or_else(|_| panic!("no {needle} in {output:?}"));
  }

  #[tokio::test]
  async fn interrupt_ends_a_batch_file_that_left_a_detached_helper() {
    let dir = TempDir::new("helper");
    let script = dir.file(
      "helper.cmd",
      concat!(
        "@powershell -NoProfile -Command \"Start-Process -WindowStyle Hidden",
        " ping -ArgumentList '-n','60','127.0.0.1'\"\r\n",
        "@echo HELPER_STARTED\r\n",
        "@ping -n 60 127.0.0.1 >nul\r\n",
      ),
    );
    let (mut process, mut exits) = spawn(&spec(&[&script.to_string_lossy()]));
    read_until(&mut process, "HELPER_STARTED").await;
    // The foreground ping, which the Ctrl-C is for.
    let pid = process.pid as u32;
    let mut buf = [0; 4096];
    while !has_children(pid).unwrap() {
      let _ =
        tokio::time::timeout(Duration::from_millis(20), process.read(&mut buf))
          .await;
    }
    // A process gets the console's Ctrl-C only once it has attached.
    let _ =
      tokio::time::timeout(Duration::from_millis(500), process.read(&mut buf))
        .await;
    process.interrupt().unwrap();
    let (code, output) = wait_exit(&mut process, &mut exits).await;
    assert_eq!(code, Some(STATUS_CONTROL_C_EXIT as i32), "{output}");
    // The helper has no part in the console, so no Ctrl-C; a hard kill
    // takes it.
    assert!(active_processes(&process) >= 1);
    process.kill(true).await.unwrap();
    wait_active(&mut process, 0).await;
  }

  #[tokio::test]
  async fn the_job_lets_a_program_break_away() {
    let (mut process, mut exits) =
      spawn(&spec(&["cmd.exe", "/d", "/c", "exit"]));
    let job = process.job.as_ref().unwrap();
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    unsafe {
      QueryInformationJobObject(
        Some(HANDLE(job.as_raw_handle())),
        JobObjectExtendedLimitInformation,
        (&raw mut limits).cast(),
        size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        None,
      )
      .unwrap();
    }
    let flags = limits.BasicLimitInformation.LimitFlags;
    assert_ne!(flags.0 & JOB_OBJECT_LIMIT_BREAKAWAY_OK.0, 0, "{flags:?}");
    wait_exit(&mut process, &mut exits).await;
  }
}
