use std::borrow::Cow;
use std::future::{Future, pending};
#[cfg(unix)]
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use crate::config::config::Config;
use crate::error::ResultLogger;
use crate::kernel::kernel_message::{
  KernelCommand, TaskContext, TaskRegistration,
};
use crate::kernel::logs::RecordKind;
use crate::kernel::phase::RunPolicy;
use crate::kernel::task::{
  ExitInfo, Run, TaskCmd, TaskDef, TaskId, TaskReport,
};
use crate::kernel::task_key::TaskKey;
use crate::kernel::task_path::TaskPath;
use crate::process::NativeProcess;
use crate::process::input::Input;
use crate::process::process::{Io, Process as _};
use crate::process::process_spec::ProcessSpec;
use crate::runner::RunnerSpec;
#[cfg(unix)]
use crate::runner::datagram::DatagramSocket;
use crate::spec::{Def, TaskLayer, TaskSpec};
#[cfg(unix)]
use crate::task::logger::LogSink;
use crate::task::logger::{LogSpec, TaskLog};
#[cfg(windows)]
use crate::task::ready::command;
#[cfg(unix)]
use crate::task::ready::wait_sd_notify;
use crate::task::ready::{ReadyCheck, ReadyConfig, wait_ready};
use crate::task::task_screen::{
  DEFAULT_SIZE, TaskScreen, TaskScreenCmd, TaskScreenEffect,
};
use crate::term::key::Key;
use crate::term::vt::emit;
use crate::term::{Screen, ScreenHandle, Winsize};
use crate::upgrade::snapshot as snap;

/// Windows has no Unix datagram sockets: the config refuses the check
/// that would need one.
#[cfg(windows)]
#[allow(dead_code)]
struct DatagramSocket;

/// An OS signal a `Signal` stop can deliver. The name table and the libc
/// mapping are generated from one list so they can't drift. On Windows
/// INT/TERM are a Ctrl-C and KILL ends the job; the rest are ignored.
macro_rules! signals {
  ($($name:literal => $variant:ident => $libc:ident,)+) => {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum Sig {
      $($variant,)+
    }

    impl Sig {
      pub fn from_name(name: &str) -> Option<Sig> {
        match name {
          $($name => Some(Sig::$variant),)+
          _ => None,
        }
      }

      pub fn name(self) -> &'static str {
        match self {
          $(Sig::$variant => $name,)+
        }
      }

      #[cfg(not(windows))]
      fn to_libc(self) -> i32 {
        match self {
          $(Sig::$variant => libc::$libc,)+
        }
      }
    }
  };
}

signals! {
  "SIGHUP" => Hup => SIGHUP,
  "SIGINT" => Int => SIGINT,
  "SIGQUIT" => Quit => SIGQUIT,
  "SIGILL" => Ill => SIGILL,
  "SIGTRAP" => Trap => SIGTRAP,
  "SIGABRT" => Abrt => SIGABRT,
  "SIGBUS" => Bus => SIGBUS,
  "SIGFPE" => Fpe => SIGFPE,
  "SIGKILL" => Kill => SIGKILL,
  "SIGUSR1" => Usr1 => SIGUSR1,
  "SIGSEGV" => Segv => SIGSEGV,
  "SIGUSR2" => Usr2 => SIGUSR2,
  "SIGPIPE" => Pipe => SIGPIPE,
  "SIGALRM" => Alrm => SIGALRM,
  "SIGTERM" => Term => SIGTERM,
  "SIGCHLD" => Chld => SIGCHLD,
  "SIGCONT" => Cont => SIGCONT,
  "SIGSTOP" => Stop => SIGSTOP,
  "SIGTSTP" => Tstp => SIGTSTP,
  "SIGTTIN" => Ttin => SIGTTIN,
  "SIGTTOU" => Ttou => SIGTTOU,
  "SIGURG" => Urg => SIGURG,
  "SIGXCPU" => Xcpu => SIGXCPU,
  "SIGXFSZ" => Xfsz => SIGXFSZ,
  "SIGVTALRM" => Vtalrm => SIGVTALRM,
  "SIGPROF" => Prof => SIGPROF,
  "SIGWINCH" => Winch => SIGWINCH,
  "SIGSYS" => Sys => SIGSYS,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StopSignal {
  Signal {
    sig: Sig,
    group: bool,
  },
  /// Typed into the task's terminal.
  Keys(Vec<Key>),
  /// A program to run, for tools that stop on a command rather than a
  /// signal (e.g. `podman compose down`). The task is expected to exit on
  /// its own once it has run.
  Cmd(Vec<String>),
}

impl Default for StopSignal {
  fn default() -> Self {
    StopSignal::Signal {
      sig: Sig::Term,
      group: true,
    }
  }
}

/// What a definition runs with: the runner, which script tasks talk to.
#[derive(Clone, Debug)]
pub struct RunCx {
  pub runner: Option<RunnerSpec>,
}

impl RunCx {
  pub fn of(config: &Config) -> Arc<RunCx> {
    Arc::new(RunCx {
      runner: config.runner.clone(),
    })
  }

  /// Whether a task with `layer` can run.
  pub(crate) fn check(&self, layer: &TaskLayer) -> anyhow::Result<()> {
    if layer.script.value().is_some() && self.runner.is_none() {
      anyhow::bail!("script command has no runner identity")
    }
    Ok(())
  }
}

/// What one run of a process task is: read from its definition when it
/// starts, and kept until the next start.
#[derive(Clone)]
pub struct ProcessRun {
  /// The kernel's number for it, which its reports are made under.
  pub number: u64,
  pub spec: ProcessSpec,
  pub stop: StopSignal,
  pub log: Option<LogSpec>,
  /// Without it the run is ready as soon as it starts.
  pub ready: Option<ReadyConfig>,
  pub scrollback_len: usize,
  pub mouse_scroll_speed: usize,
}

impl ProcessRun {
  /// A run of `spec`, for the task at `path`, which names its log.
  fn of(cx: &RunCx, number: u64, spec: &TaskSpec, path: &str) -> ProcessRun {
    ProcessRun {
      number,
      spec: crate::config::task::process_spec(spec, cx.runner.as_ref()),
      stop: spec.stop.clone(),
      log: spec.log.clone().map(|log| LogSpec {
        config: log,
        name: path.to_string(),
      }),
      ready: spec.ready.clone(),
      scrollback_len: spec.scrollback_len,
      mouse_scroll_speed: spec.mouse_scroll_speed,
    }
  }
}

/// A process task made from a definition: what the kernel keeps of it,
/// around a fresh screen. Its origin, deps, pin and place are the
/// caller's to set.
pub fn process_task(
  cx: &Arc<RunCx>,
  task_id: TaskId,
  key: Option<TaskKey>,
  def: Def,
) -> anyhow::Result<TaskRegistration> {
  cx.check(def.flat())?;
  let screen = Screen::new(DEFAULT_SIZE, def.spec().scrollback_len);
  Ok(registration(
    cx,
    task_id,
    key,
    def,
    None,
    0,
    screen,
    Inherited::default(),
  ))
}

/// A process task around its saved screen and what this image `inherited`.
/// `run` is what the run under way started from, when the task was
/// redefined since.
pub fn process_task_resumed(
  cx: &Arc<RunCx>,
  task_id: TaskId,
  key: Option<TaskKey>,
  def: Def,
  run: Option<Def>,
  saved: &snap::Task,
  inherited: Inherited,
) -> anyhow::Result<TaskRegistration> {
  cx.check(def.flat())?;
  if let Some(run) = &run {
    cx.check(run.flat())?;
  }
  let screen = Screen::from_snapshot(&saved.process.screen)?;
  Ok(registration(
    cx, task_id, key, def, run, saved.runs, screen, inherited,
  ))
}

/// What of a saved task only an exec hands on to the next image: its child
/// and the descriptors.
#[derive(Default)]
#[cfg_attr(windows, allow(dead_code))]
pub struct Inherited {
  instance: Option<snap::Instance>,
  sd_notify: Option<snap::SdNotifySocket>,
}

impl Inherited {
  /// The kernel waits for a ready report only in a restored `Running`
  /// state; in any other it keeps what it has (a `Ready` task stays ready
  /// when the new config adds a check), so no check runs.
  #[cfg(unix)]
  pub fn of(saved: &snap::Task) -> Inherited {
    let mut instance = saved.process.instance.clone();
    if let Some(instance) = &mut instance
      && !matches!(saved.state, snap::TaskState::Running {})
    {
      instance.ready_sent = true;
    }
    Inherited {
      instance,
      sd_notify: saved.process.sd_notify.clone(),
    }
  }
}

/// `def` is the task's definition; `run`, what the run under way
/// started from when that is older; `number`, that run's or the last's.
#[allow(clippy::too_many_arguments)]
fn registration(
  cx: &Arc<RunCx>,
  task_id: TaskId,
  key: Option<TaskKey>,
  def: Def,
  run: Option<Def>,
  number: u64,
  screen: Screen,
  inherited: Inherited,
) -> TaskRegistration {
  let handle = ScreenHandle::new(screen.frame());
  let task_handle = handle.clone();
  let (space, path) = match key.clone() {
    Some(key) => (key.space, Some(key.path)),
    None => (Default::default(), None),
  };
  let spec = def.spec().clone();
  // The kernel's run fields are the run's; the next run is the task's.
  let (run, next) = match run {
    Some(run) => (run, Some(def)),
    None => (def, None),
  };
  let name = path.as_ref().map_or("", TaskPath::as_str);
  let process_run = ProcessRun::of(cx, number, run.spec(), name);
  let policy = RunPolicy::of(&run);
  let copier = cx.clone();
  TaskRegistration::async_task(
    task_id,
    TaskDef {
      kind: policy.kind,
      ready: policy.ready,
      restart: spec.autorestart,
      stop_timeout: policy.stop_timeout,
      space,
      path,
      label: spec.label.clone(),
      place: Default::default(),
      vt: Some(handle),
      tags: spec.all_tags(),
      pinned: false,
      saved_pin: false,
      def: Some(run),
      origin: Default::default(),
      next,
      make_copy: Some(Arc::new(move |task_id, key, def| {
        process_task(&copier, task_id, key, def)
      })),
    },
    {
      let cx = cx.clone();
      move |ctx, receiver| async move {
        process_main(
          ctx,
          receiver,
          screen,
          task_handle,
          cx,
          process_run,
          inherited,
        )
        .await;
      }
    },
  )
}

/// What the task tracks about its current child besides the process
/// itself; carried across an upgrade with it.
#[derive(Default)]
struct Instance {
  /// Where the reaper hands the exit status; gone once it has.
  exits: Option<UnboundedReceiver<ExitInfo>>,
  exit_info: Option<ExitInfo>,
  stdout_eof: bool,
  ready_sent: bool,
  /// A stop was sent: no ready check runs.
  stop_sent: bool,
  input: Input,
}

impl Instance {
  fn exited(&mut self, info: ExitInfo, process: Option<&mut NativeProcess>) {
    self.exit_info = Some(info);
    self.exits = None;
    if let Some(p) = process {
      p.on_exited();
    }
  }

  /// Has the screen look for the log ready check's text, unless the
  /// instance is ready already.
  fn look_for_ready(&self, ready: &Option<ReadyConfig>, screen: &mut Screen) {
    let needle = log_needle(ready).filter(|_| !self.ready_sent);
    screen.look_for(needle.cloned());
  }

  /// True when this makes the instance ready: the screen saw the log ready
  /// check's text.
  fn log_ready(&mut self, screen: &mut Screen) -> bool {
    if !screen.take_found() || self.ready_sent {
      return false;
    }
    screen.look_for(None);
    self.ready_sent = true;
    true
  }
}

#[cfg(unix)]
fn sd_notify_snapshot(
  sd_notify: Option<&DatagramSocket>,
) -> Option<snap::SdNotifySocket> {
  sd_notify.map(|socket| snap::SdNotifySocket {
    path: socket.path().to_string_lossy().into_owned(),
    fd: socket.raw_fd(),
  })
}

#[cfg(not(unix))]
fn sd_notify_snapshot(
  _sd_notify: Option<&DatagramSocket>,
) -> Option<snap::SdNotifySocket> {
  None
}

/// The text a log ready check waits for.
fn log_needle(ready: &Option<ReadyConfig>) -> Option<&String> {
  match ready {
    Some(ReadyConfig {
      check: ReadyCheck::Log(needle),
      ..
    }) => Some(needle),
    _ => None,
  }
}

#[cfg(unix)]
fn has_sd_notify_check(config: &ProcessRun) -> bool {
  matches!(
    config.ready,
    Some(ReadyConfig {
      check: ReadyCheck::SdNotify,
      ..
    })
  )
}

/// The spec a run starts with: the task's, plus `NOTIFY_SOCKET` for an
/// sd_notify check. Its socket is bound at the first such run and kept
/// for the task's life; a run without the check lets it go.
#[cfg(unix)]
fn sd_notify_spec<'a>(
  ctx: &TaskContext,
  cx: &RunCx,
  config: &'a ProcessRun,
  sd_notify: &mut Option<DatagramSocket>,
) -> Result<Cow<'a, ProcessSpec>, String> {
  if !has_sd_notify_check(config) {
    *sd_notify = None;
    return Ok(Cow::Borrowed(&config.spec));
  }
  if sd_notify.is_none() {
    let bound = crate::runner::lockfile::sd_notify_socket_path(
      cx.runner.as_ref(),
      ctx.task_id.0,
    )
    .and_then(|path| Ok(DatagramSocket::bind(path)?));
    match bound {
      Ok(socket) => *sd_notify = Some(socket),
      Err(err) => {
        return Err(format!(
          "\x1b[31mCannot bind the sd_notify socket: {err:#}\x1b[0m\r\n"
        ));
      }
    }
  }
  let socket = sd_notify.as_ref().expect("bound above");
  // What the previous instance sent must not count for this one.
  socket.drain();
  let mut spec = config.spec.clone();
  spec.env("NOTIFY_SOCKET", socket.path().to_string_lossy());
  Ok(Cow::Owned(spec))
}

#[cfg(not(unix))]
fn sd_notify_spec<'a>(
  _ctx: &TaskContext,
  _cx: &RunCx,
  config: &'a ProcessRun,
  _sd_notify: &mut Option<DatagramSocket>,
) -> Result<Cow<'a, ProcessSpec>, String> {
  Ok(Cow::Borrowed(&config.spec))
}

fn snapshot(
  process: Option<&NativeProcess>,
  task_screen: &TaskScreen,
  instance: &Instance,
  sd_notify: Option<&DatagramSocket>,
) -> snap::ProcessTask {
  #[cfg(unix)]
  let instance = process.map(|p| snap::Instance {
    pid: p.pid(),
    master_fd: p.master_fd(),
    exit: instance.exit_info.map(Into::into),
    stdout_eof: instance.stdout_eof,
    ready_sent: instance.ready_sent,
    stop_sent: instance.stop_sent,
    input: snap::to_base64(&instance.input.to_vec()),
    log_path: task_screen
      .log()
      .map(|log| log.path().to_string_lossy().into_owned()),
  });
  #[cfg(not(unix))]
  let instance = {
    let _ = (process, instance);
    None
  };
  snap::ProcessTask {
    sd_notify: sd_notify_snapshot(sd_notify),
    instance,
    screen: task_screen.screen().snapshot(),
  }
}

#[allow(clippy::too_many_arguments)]
async fn process_main(
  ctx: TaskContext,
  mut receiver: UnboundedReceiver<TaskCmd>,
  screen: Screen,
  handle: ScreenHandle,
  cx: Arc<RunCx>,
  // The run under way, or the last one: what the task stops, checks and
  // logs by.
  mut config: ProcessRun,
  inherited: Inherited,
) {
  let mut task_screen =
    TaskScreen::new(ctx.task_id, screen, handle, config.mouse_scroll_speed);
  let mut screen_effects: Vec<TaskScreenEffect> = Vec::new();
  let mut log_lines: Vec<String> = Vec::new();

  // The child must not outlive this future (it panicked, or the kernel
  // went away): one that ignores SIGHUP survives the PTY's hangup. Like
  // every hard kill, this takes the whole tree; `group` is the stop's.
  let mut process =
    scopeguard::guard(None, |process| process.map_or((), abandon));
  let mut instance = Instance::default();
  let mut read_buf = [0u8; 8 * 1024];
  // Until when a run that is ending waits for a log without room.
  let mut room_by: Option<tokio::time::Instant> = None;
  // Frozen for an upgrade: no reads until thawed.
  let mut frozen = false;
  // The ready check that polls, while the task is starting.
  let mut probe: Option<ProbeFuture> = None;
  // The socket of an sd_notify check: bound at the first start of a run
  // with the check, kept for the task's life, inherited across an upgrade.
  #[cfg(unix)]
  let mut sd_notify: Option<DatagramSocket> =
    inherited.sd_notify.and_then(|saved| {
      DatagramSocket::adopt(saved.fd, PathBuf::from(&saved.path))
        .map_err(|err| {
          log::error!("Failed to adopt sd_notify socket {}: {err}", saved.path)
        })
        .ok()
    });
  #[cfg(not(unix))]
  let mut sd_notify: Option<DatagramSocket> = None;

  #[cfg(unix)]
  if let Some(saved) = inherited.instance {
    match adopt_native(&saved, config.spec.pty) {
      Ok((adopted, receiver)) => {
        *process = Some(adopted);
        task_screen.set_pipe_output(!config.spec.pty);
        instance.exits = receiver;
        instance.exit_info = saved.exit.map(Into::into);
        instance.stdout_eof = saved.stdout_eof;
        instance.ready_sent = saved.ready_sent;
        instance.stop_sent = saved.stop_sent;
        match snap::from_base64(&saved.input) {
          Ok(input) => instance.input.typed(&input),
          Err(err) => log::error!("Lost what was typed: {err:#}"),
        }
        let screen = task_screen.screen_mut();
        instance.look_for_ready(&config.ready, screen);
        if instance.log_ready(screen) {
          ctx.report(config.number, TaskReport::Ready);
        }
        probe = start_probe(&config, &instance, sd_notify.as_ref());
        let log = saved.log_path.map(|path| LogSink {
          path: path.into(),
          append: true,
        });
        task_screen.set_log(&ctx, log);
      }
      Err(err) => {
        log::error!("Failed to adopt child {}: {err}", saved.pid);
        // No process to wait for: without this report the task would
        // stay active forever.
        stopped(&ctx, config.number, &mut task_screen, ExitInfo::error());
      }
    }
  }
  #[cfg(not(unix))]
  let _ = inherited;

  loop {
    // While frozen the process stays as the snapshot has it.
    if !frozen
      && instance.stdout_eof
      && let Some(info) = instance.exit_info
      && process.take().is_some()
    {
      stopped(&ctx, config.number, &mut task_screen, info);
    }

    enum Next {
      Cmd(Option<TaskCmd>),
      Io(Io),
      LogRoom(bool),
      Exited(Option<ExitInfo>),
      Ready,
      DragScroll,
      SyncTimeout,
    }
    // The program waits for a log slower than it is, but its end does not:
    // from the stop on, each wait has a deadline.
    let ending = instance.stop_sent || instance.exit_info.is_some();
    let has_room = task_screen.log().is_none_or(TaskLog::has_room);
    room_by = match ending && !has_room {
      true => room_by.or_else(|| Some(tokio::time::Instant::now() + LOG_FLUSH)),
      false => None,
    };
    let room_fut = async {
      match (task_screen.log(), room_by) {
        (Some(log), Some(by)) => {
          tokio::time::timeout_at(by, log.room()).await.is_ok()
        }
        (Some(log), None) if !has_room => {
          log.room().await;
          true
        }
        (Some(_) | None, _) => pending().await,
      }
    };
    let io_fut = async {
      match process.as_mut() {
        Some(p) if !frozen => {
          let reads = !instance.stdout_eof && has_room;
          let output = reads.then_some(&mut read_buf[..]);
          p.io(output, instance.input.next()).await
        }
        _ => pending().await,
      }
    };
    let exit_fut = async {
      match instance.exits.as_mut() {
        Some(exits) => exits.recv().await,
        None => pending().await,
      }
    };
    let probe_fut = async {
      match probe.as_mut() {
        Some(probe) => probe.await,
        None => pending().await,
      }
    };
    // A selection dragged to the top or bottom row keeps scrolling while
    // the pointer rests there.
    let drag_scroll_at = task_screen.drag_scroll_deadline();
    let drag_scroll_fut = async {
      match drag_scroll_at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => pending().await,
      }
    };
    // A synchronized update the program never ends is painted anyway.
    let sync_at = task_screen.sync_deadline();
    let sync_fut = async {
      match sync_at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => pending().await,
      }
    };
    let next = tokio::select! {
      cmd = receiver.recv() => Next::Cmd(cmd),
      io = io_fut => Next::Io(io),
      has_room = room_fut => Next::LogRoom(has_room),
      info = exit_fut => Next::Exited(info),
      () = probe_fut => Next::Ready,
      () = drag_scroll_fut => Next::DragScroll,
      () = sync_fut => Next::SyncTimeout,
    };

    match next {
      Next::Cmd(None) => break,
      Next::Cmd(Some(cmd)) => match cmd {
        TaskCmd::Start(run) => {
          // The kernel gave up on a process that is still here.
          if let Some(process) = process.take() {
            abandon(process);
          }
          instance = Instance::default();
          let Run { number, spec, path } = *run;
          config.number = number;
          if let Some(spec) = spec {
            let path = path.as_ref().map_or("", TaskPath::as_str);
            config = ProcessRun::of(&cx, number, &spec, path);
          }
          let spec = match sd_notify_spec(&ctx, &cx, &config, &mut sd_notify) {
            Ok(spec) => spec,
            Err(message) => {
              task_screen.process(message.as_bytes(), &mut screen_effects);
              screen_effects.clear();
              stopped(&ctx, config.number, &mut task_screen, ExitInfo::error());
              continue;
            }
          };
          match start_instance(&ctx, &config, &spec, &mut task_screen) {
            Ok((p, receiver)) => {
              instance.look_for_ready(&config.ready, task_screen.screen_mut());
              probe = start_probe(&config, &instance, sd_notify.as_ref());
              // Its path may name the pid.
              let log = config.log.as_ref();
              let log = log.and_then(|log| log.resolve(ctx.task_id.0, p.pid()));
              task_screen.set_log(&ctx, log);
              *process = Some(p);
              instance.exits = Some(receiver);
            }
            Err(message) => {
              task_screen.process(message.as_bytes(), &mut screen_effects);
              screen_effects.clear();
              stopped(&ctx, config.number, &mut task_screen, ExitInfo::error());
            }
          }
        }
        TaskCmd::Stop => {
          probe = None;
          instance.stop_sent = true;
          if let Some(p) = process.as_mut() {
            stop_process(
              p,
              &mut instance.input,
              &config.stop,
              task_screen.screen(),
              &config.spec,
            )
            .await;
          }
        }
        TaskCmd::Kill => {
          probe = None;
          instance.stop_sent = true;
          if let Some(p) = process.as_mut() {
            p.kill(true).await.log_ignore();
          }
        }
        TaskCmd::Freeze(number) => {
          // An exit the reaper collected before reaping paused is already
          // queued; the snapshot must carry it.
          if let Some(info) = instance
            .exits
            .as_mut()
            .and_then(|receiver| receiver.try_recv().ok())
          {
            instance.exited(info, process.as_mut());
          }
          if let Some(log) = task_screen.log()
            && tokio::time::timeout(LOG_FLUSH, log.flush()).await.is_err()
          {
            let path = log.path().display();
            log::warn!("{path} is stuck: what is not in it yet is lost");
          }
          frozen = true;
          probe = None;
          let saved = snapshot(
            process.as_ref(),
            &task_screen,
            &instance,
            sd_notify.as_ref(),
          );
          ctx.send(KernelCommand::TaskFrozen(number, Box::new(saved)));
        }
        TaskCmd::Thaw => {
          frozen = false;
          if process.is_some() {
            probe = start_probe(&config, &instance, sd_notify.as_ref());
          }
        }
        TaskCmd::Msg(msg) => match msg.downcast::<TaskScreenCmd>() {
          Ok(cmd) => {
            task_screen.handle_cmd(*cmd, &mut screen_effects);
            apply_effects(
              &ctx,
              &mut screen_effects,
              process.as_mut(),
              &mut instance.input,
              task_screen.screen(),
            );
          }
          Err(_) => log::error!("ProcessTask received unknown Msg"),
        },
      },

      // Each instance exits once; `None` means the reaper is gone.
      Next::Exited(Some(info)) => {
        probe = None;
        instance.exited(info, process.as_mut());
      }
      Next::Exited(None) => instance.exits = None,
      Next::Ready => {
        probe = None;
        instance.ready_sent = true;
        ctx.report(config.number, TaskReport::Ready);
      }
      Next::DragScroll => task_screen.drag_scroll_tick(),
      Next::SyncTimeout => task_screen.sync_timeout(),
      Next::Io(Io::Read(Ok(0))) => {
        instance.stdout_eof = true;
        // Nothing more will end an open synchronized update.
        task_screen.sync_timeout();
      }
      Next::Io(Io::Read(Ok(n))) => {
        task_screen.process(&read_buf[..n], &mut screen_effects);
        if instance.log_ready(task_screen.screen_mut()) {
          ctx.report(config.number, TaskReport::Ready);
        }
        task_screen.take_log_lines(&mut log_lines);
        let open = task_screen.screen().open_log_line();
        let lines = log_lines.drain(..).map(RecordKind::Line);
        ctx.logs().push(ctx.task_id, lines, open);
        apply_effects(
          &ctx,
          &mut screen_effects,
          process.as_mut(),
          &mut instance.input,
          task_screen.screen(),
        );
      }
      Next::Io(Io::Read(Err(e))) => {
        log::warn!("Process read error: {}", e);
        instance.stdout_eof = true;
        task_screen.sync_timeout();
      }
      Next::Io(Io::Written(Ok(n))) => instance.input.taken(n),
      Next::Io(Io::Written(Err(e))) => {
        log::warn!("Process write error: {}", e);
        instance.input = Input::default();
      }
      Next::LogRoom(true) => (),
      Next::LogRoom(false) => {
        log::warn!("The log is stuck: the last of the run is not in it.");
        task_screen.give_up_log();
      }
    }
  }
}

/// How long a freeze, or a run that is ending, waits for the log.
const LOG_FLUSH: Duration = Duration::from_secs(2);

type ProbeFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

/// The ready check that waits, unless the instance is ready, is being
/// stopped, or has exited: a polled check, or the sd_notify socket's read.
fn start_probe(
  config: &ProcessRun,
  instance: &Instance,
  sd_notify: Option<&DatagramSocket>,
) -> Option<ProbeFuture> {
  if instance.ready_sent || instance.stop_sent || instance.exit_info.is_some() {
    return None;
  }
  match &config.ready {
    Some(ReadyConfig {
      check: ReadyCheck::Probe { probe, interval },
      ..
    }) => Some(Box::pin(wait_ready(
      probe.clone(),
      *interval,
      config.spec.clone(),
    ))),
    Some(ReadyConfig {
      check: ReadyCheck::SdNotify,
      ..
    }) => sd_notify_wait(sd_notify),
    Some(ReadyConfig {
      check: ReadyCheck::Log(_),
      ..
    })
    | None => None,
  }
}

/// The wait for `READY=1` on the task's sd_notify socket.
#[cfg(unix)]
fn sd_notify_wait(sd_notify: Option<&DatagramSocket>) -> Option<ProbeFuture> {
  sd_notify
    .map(|socket| Box::pin(wait_sd_notify(socket.reader())) as ProbeFuture)
}

#[cfg(not(unix))]
fn sd_notify_wait(_sd_notify: Option<&DatagramSocket>) -> Option<ProbeFuture> {
  None
}

fn start_instance(
  ctx: &TaskContext,
  run: &ProcessRun,
  spec: &ProcessSpec,
  task_screen: &mut TaskScreen,
) -> Result<(NativeProcess, UnboundedReceiver<ExitInfo>), String> {
  let size = task_screen.winsize();
  task_screen.reset_screen(run.scrollback_len, run.mouse_scroll_speed);
  task_screen.set_pipe_output(!spec.pty);
  match spawn_native(ctx, spec, size) {
    Ok(spawned) => {
      ctx.logs().push(ctx.task_id, [RecordKind::Started], None);
      ctx.report(run.number, TaskReport::Started);
      Ok(spawned)
    }
    Err(err) => {
      log::warn!("Process spawn error: {:#}", err);
      Err(spawn_error_message(spec, &err))
    }
  }
}

/// Reports that the program is gone (or never started): its last line
/// and the exit go to the log first.
fn stopped(
  ctx: &TaskContext,
  run: u64,
  task_screen: &mut TaskScreen,
  info: ExitInfo,
) {
  if task_screen.clear_progress() {
    ctx.send(KernelCommand::TaskProgress(None));
  }
  task_screen.screen_mut().finish_log_line();
  let mut lines = Vec::new();
  task_screen.take_log_lines(&mut lines);
  let records = lines.into_iter().map(RecordKind::Line);
  let records = records.chain([RecordKind::Exited(info)]);
  ctx.logs().push(ctx.task_id, records, None);
  ctx.report(run, TaskReport::Stopped(info));
}

/// What the task's screen shows when its program could not start.
fn spawn_error_message(spec: &ProcessSpec, err: &anyhow::Error) -> String {
  format!(
    "\x1b[31mCannot start `{}`: {}\x1b[0m\r\n",
    spec.prog,
    err.root_cause()
  )
}

/// `input` is what waits to be written to the process, if there is one.
fn apply_effects(
  ctx: &TaskContext,
  effects: &mut Vec<TaskScreenEffect>,
  mut process: Option<&mut NativeProcess>,
  input: &mut Input,
  vt: &Screen,
) {
  for effect in effects.drain(..) {
    match effect {
      // No process to type into.
      TaskScreenEffect::Reply(_)
      | TaskScreenEffect::Typed(_)
      | TaskScreenEffect::Key(_)
      | TaskScreenEffect::Paste(_)
        if process.is_none() => {}
      TaskScreenEffect::Reply(bytes) => input.reply(&bytes),
      TaskScreenEffect::Typed(bytes) => input.typed(&bytes),
      TaskScreenEffect::Key(key) => type_key(input, vt, &key),
      TaskScreenEffect::Paste(text) => {
        let mut buf = Vec::new();
        emit::paste(&mut buf, &text, vt.bracketed_paste());
        input.typed(&buf);
      }
      TaskScreenEffect::Resize(size) => {
        if let Some(p) = process.as_mut() {
          p.resize(size).log_ignore();
        }
      }
      TaskScreenEffect::Bell => ctx.send(KernelCommand::TaskBell),
      TaskScreenEffect::Notify {
        title,
        body,
        urgency,
      } => ctx.send(KernelCommand::TaskNotify {
        title,
        body,
        urgency,
      }),
      TaskScreenEffect::Progress(progress) => {
        ctx.send(KernelCommand::TaskProgress(progress));
      }
    }
  }
}

fn type_key(input: &mut Input, vt: &Screen, key: &Key) {
  let mut buf = Vec::new();
  vt.encode_key(&mut buf, key);
  input.typed(&buf);
}

/// Ends a process no one waits for any more, and its tree.
fn abandon(mut process: NativeProcess) {
  process.send_signal(9, true).log_ignore();
}

#[cfg(not(windows))]
async fn stop_process(
  process: &mut NativeProcess,
  input: &mut Input,
  stop: &StopSignal,
  vt: &Screen,
  spec: &ProcessSpec,
) {
  match stop {
    StopSignal::Signal { sig, group } => {
      process.send_signal(sig.to_libc(), *group).log_ignore();
    }
    StopSignal::Keys(keys) => {
      for key in keys {
        type_key(input, vt, key);
      }
    }
    StopSignal::Cmd(argv) => run_stop_cmd(spec, argv),
  }
}

#[cfg(windows)]
async fn stop_process(
  process: &mut NativeProcess,
  input: &mut Input,
  stop: &StopSignal,
  vt: &Screen,
  spec: &ProcessSpec,
) {
  match stop {
    // Windows has no signals: INT/TERM are a Ctrl-C, which reaches the whole
    // console whatever `group` says; KILL ends the job, or the process
    // alone without `group`. The rest have no equivalent.
    StopSignal::Signal { sig, group } => match sig {
      Sig::Int | Sig::Term => process.interrupt().log_ignore(),
      Sig::Kill => process.kill(*group).await.log_ignore(),
      _ => log::debug!("{sig:?} has no Windows equivalent; ignoring"),
    },
    StopSignal::Keys(keys) => {
      for key in keys {
        type_key(input, vt, key);
      }
    }
    StopSignal::Cmd(argv) => run_stop_cmd(spec, argv),
  }
}

fn run_stop_cmd(spec: &ProcessSpec, argv: &[String]) {
  #[cfg(unix)]
  {
    let cmd = format!("{argv:?}");
    let spawned = crate::process::unix_process::spawn_command(
      argv,
      spec,
      Box::new(move |info| match info.code {
        Some(127) => log::warn!(
          "Stop command {cmd} exited with 127 (not found or not executable)"
        ),
        _ => log::debug!("Stop command exited: {info}"),
      }),
    );
    if let Err(err) = spawned {
      log::warn!("Stop command {argv:?} cannot run: {err}");
    }
  }
  #[cfg(windows)]
  {
    let Some(cmd) = command(argv, spec) else {
      return;
    };
    tokio::spawn(async move {
      if let Err(err) = tokio::process::Command::from(cmd).status().await {
        log::warn!("Stop command failed: {err}");
      }
    });
  }
}

fn spawn_native(
  ctx: &TaskContext,
  spec: &ProcessSpec,
  size: Winsize,
) -> anyhow::Result<(NativeProcess, UnboundedReceiver<ExitInfo>)> {
  let (exit_sender, exits) = unbounded_channel();

  #[cfg(unix)]
  {
    let process = crate::process::unix_process::UnixProcess::spawn(
      ctx.task_id,
      spec,
      size,
      Box::new(move |info| {
        let _ = exit_sender.send(info);
      }),
    )?;
    Ok((process, exits))
  }

  #[cfg(windows)]
  {
    use anyhow::Context as _;
    let process = crate::process::win_process::WinProcess::spawn(
      ctx.task_id,
      spec,
      size,
      Box::new(move |exit_code| {
        let info = match exit_code {
          Some(code) => ExitInfo::code(code),
          None => ExitInfo::error(),
        };
        let _ = exit_sender.send(info);
      }),
    )
    .context("WinProcess::spawn")?;
    Ok((process, exits))
  }
}

#[cfg(unix)]
fn adopt_native(
  saved: &snap::Instance,
  pty: bool,
) -> std::io::Result<(NativeProcess, Option<UnboundedReceiver<ExitInfo>>)> {
  let process = crate::process::unix_process::UnixProcess::adopt(
    saved.pid,
    saved.master_fd,
    pty,
    saved.exit.is_some(),
  )?;
  // The previous image already collected this exit, freeing the pid for
  // reuse: waiting on it could catch an unrelated child.
  if saved.exit.is_some() {
    return Ok((process, None));
  }
  let (exit_sender, exits) = unbounded_channel();
  crate::process::unix_processes_waiter::UnixProcessesWaiter::wait_for(
    process.pid,
    0,
    Box::new(move |info| {
      let _ = exit_sender.send(info);
    }),
  );
  Ok((process, Some(exits)))
}

#[cfg(not(windows))]
#[cfg(test)]
mod tests {
  /// A saved task as a runner resumes it, around its child.
  #[cfg(unix)]
  fn resumed(saved: &snap::Task) -> TaskRegistration {
    crate::task::config_tasks::saved_task_registration(
      &crate::config::config::Config::make_default(),
      TaskId(saved.id),
      saved,
      Inherited::of(saved),
    )
    .unwrap()
  }

  use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

  use crate::kernel::kernel::Kernel;
  use crate::kernel::kernel_message::{
    KernelCommand, SpaceSelector, TaskContext, TaskSelector, Verb,
  };
  use crate::kernel::task::{RestartMode, TaskId, TaskKind, TaskState};
  use crate::kernel::task_path::TaskPath;
  use crate::spec::TaskEntryYaml;
  use crate::test_util::{saved_task, spec};

  use super::*;

  /// Registers a process task at `path` made from the definition `yaml`.
  fn spawn_process_task(
    parent: &TaskContext,
    path: &str,
    yaml: &str,
  ) -> TaskId {
    let cx = Arc::new(RunCx { runner: None });
    let key = TaskKey::default_space(TaskPath::new(path).unwrap());
    let spec: TaskEntryYaml = serde_yaml::from_str(yaml).unwrap();
    let flat = TaskLayer::from_entry(&spec, &std::env::temp_dir()).unwrap();
    let def = Def::of(flat).unwrap();
    let task_id = parent.alloc_id();
    let registration = process_task(&cx, task_id, Some(key), def).unwrap();
    drop(parent.register_task(registration));
    task_id
  }

  /// What a definition says, as YAML: a path in it quoted.
  fn yaml_path(path: &std::path::Path) -> String {
    format!("'{}'", path.display())
  }

  async fn resolve(pc: &TaskContext, path: &str) -> TaskId {
    let rx = pc.list_tasks(TaskSelector::Glob(
      SpaceSelector::default_space(),
      path.to_string(),
    ));
    let tasks = tokio::time::timeout(Duration::from_secs(1), rx)
      .await
      .expect("timed out resolving path");
    match &tasks[..] {
      [task] => task.id,
      _ => panic!("path did not resolve: {path}"),
    }
  }

  #[tokio::test]
  async fn proc_output_is_logged_via_direct_observer() {
    let nanos = SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .unwrap()
      .as_nanos();
    let mut log_path = std::env::temp_dir();
    log_path.push(format!("dekit_log_{}_{}.log", std::process::id(), nanos));

    let kernel = Kernel::new();
    let pc = kernel.context();

    let id = spawn_process_task(
      &pc,
      "logged",
      &format!(
        "{{cmd: [sh, -c, printf hello-log], log: {{file: {}, mode: truncate}}}}",
        yaml_path(&log_path)
      ),
    );
    pc.send(KernelCommand::Act(Verb::Start, TaskSelector::Id(id), None));

    let kernel_task = tokio::spawn(kernel.run());

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
      if let Ok(contents) = std::fs::read_to_string(&log_path)
        && contents.contains("hello-log")
      {
        break;
      }
      assert!(Instant::now() < deadline, "log file never got output");
      tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // The SIGCHLD waiter isn't running in unit tests, so the task never
    // transitions to Exited on its own; remove it explicitly to unblock quit.
    let id = resolve(&pc, "logged").await;
    pc.send(KernelCommand::Remove(TaskSelector::Id(id), None));
    pc.send(KernelCommand::Quit);
    tokio::time::timeout(Duration::from_secs(2), kernel_task)
      .await
      .expect("timed out waiting for kernel to quit")
      .unwrap();

    let _ = std::fs::remove_file(&log_path);
  }

  #[tokio::test]
  async fn log_path_is_resolved_with_real_pid() {
    let nanos = SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .unwrap()
      .as_nanos();
    let mut dir = std::env::temp_dir();
    dir.push(format!("dekit_pidlog_{}_{}", std::process::id(), nanos));
    std::fs::create_dir_all(&dir).unwrap();

    let kernel = Kernel::new();
    let pc = kernel.context();

    let id = spawn_process_task(
      &pc,
      "pidlog",
      &format!(
        "{{cmd: [sh, -c, printf hi], log: {{file: {}, mode: truncate}}}}",
        yaml_path(&dir.join("{pid}.log"))
      ),
    );
    pc.send(KernelCommand::Act(Verb::Start, TaskSelector::Id(id), None));

    let kernel_task = tokio::spawn(kernel.run());

    let deadline = Instant::now() + Duration::from_secs(2);
    let pid = loop {
      let found = std::fs::read_dir(&dir)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .find(|entry| {
          std::fs::read_to_string(entry.path()).is_ok_and(|c| c.contains("hi"))
        })
        .and_then(|entry| {
          entry
            .path()
            .file_stem()
            .and_then(|stem| stem.to_str()?.parse::<u32>().ok())
        });
      if let Some(pid) = found {
        break pid;
      }
      assert!(Instant::now() < deadline, "pid-named log never got output");
      tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_ne!(pid, 0, "log file should be named after a real pid");

    let id = resolve(&pc, "pidlog").await;
    pc.send(KernelCommand::Remove(TaskSelector::Id(id), None));
    pc.send(KernelCommand::Quit);
    tokio::time::timeout(Duration::from_secs(2), kernel_task)
      .await
      .expect("timed out waiting for kernel to quit")
      .unwrap();

    let _ = std::fs::remove_dir_all(&dir);
  }

  #[tokio::test]
  async fn stop_cmd_runs_in_the_task_dir() {
    let nanos = SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .unwrap()
      .as_nanos();
    let mut dir = std::env::temp_dir();
    dir.push(format!("dekit_stopcmd_{}_{}", std::process::id(), nanos));
    std::fs::create_dir_all(&dir).unwrap();

    let kernel = Kernel::new();
    let pc = kernel.context();

    let stops = [
      ("by_cmd", "[touch, by_cmd]"),
      ("by_sh", "[sh, -c, 'printf done > by_sh']"),
    ];
    for (name, stop) in stops {
      let id = spawn_process_task(
        &pc,
        name,
        &format!(
          "{{cmd: [sleep, '100'], cwd: {}, stop: {{cmd: {stop}}}}}",
          yaml_path(&dir)
        ),
      );
      pc.send(KernelCommand::Act(Verb::Start, TaskSelector::Id(id), None));
    }

    let kernel_task = tokio::spawn(kernel.run());

    let mut ids = Vec::new();
    for name in ["by_cmd", "by_sh"] {
      let id = resolve(&pc, name).await;
      pc.send(KernelCommand::Act(Verb::Stop, TaskSelector::Id(id), None));
      ids.push(id);
    }

    let deadline = Instant::now() + Duration::from_secs(2);
    while !(dir.join("by_cmd").exists() && dir.join("by_sh").exists()) {
      assert!(Instant::now() < deadline, "a stop command never ran");
      tokio::time::sleep(Duration::from_millis(10)).await;
    }

    for id in ids {
      pc.send(KernelCommand::Act(Verb::Kill, TaskSelector::Id(id), None));
      pc.send(KernelCommand::Remove(TaskSelector::Id(id), None));
    }
    pc.send(KernelCommand::Quit);
    tokio::time::timeout(Duration::from_secs(2), kernel_task)
      .await
      .expect("timed out waiting for kernel to quit")
      .unwrap();

    let _ = std::fs::remove_dir_all(&dir);
  }

  /// A saved task comes back as its spec says, and goes on with the run
  /// it was in.
  #[test]
  fn a_saved_task_comes_back_as_its_spec_says() {
    let idle = snap::TaskState::Idle {};
    let mut saved = saved_task("ember-forge", "{cmd: [forge]}", idle);
    let def = |saved: &snap::Task| {
      crate::task::config_tasks::saved_task_registration(
        &crate::config::config::Config::make_default(),
        TaskId(1),
        saved,
        Inherited::default(),
      )
      .unwrap()
      .def
    };
    assert_eq!(def(&saved).label, None);
    saved.base =
      spec("{label: Forge, type: job, cmd: [forge], autorestart: on-failure}");
    let restored = def(&saved);
    assert_eq!(restored.label.as_deref(), Some("Forge"));
    assert_eq!(restored.kind, TaskKind::Job);
    assert_eq!(restored.restart, RestartMode::OnFailure);
    // Saved mid-run since an edit: the run goes on as it started, and
    // the edit is the next run's.
    saved.base = spec("{cmd: [forge]}");
    saved.changes = spec("{label: v2, cmd: [forge, --v2]}");
    saved.run_spec =
      Some(spec("{type: job, cmd: [forge], stop: {timeout: 9s}}"));
    let restored = def(&saved);
    let argv = |def: Option<&Def>| def?.flat().entry().argv();
    assert_eq!(argv(restored.def.as_ref()), Some(vec!["forge".into()]));
    assert_eq!(restored.kind, TaskKind::Job);
    assert_eq!(restored.stop_timeout, Duration::from_secs(9));
    assert_eq!(restored.label.as_deref(), Some("v2"));
    let next = restored.next.expect("the edit is the next run's");
    assert_eq!(next.spec().kind, TaskKind::Service);
    assert_eq!(argv(Some(&next)), Some(vec!["forge".into(), "--v2".into()]));
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn failed_adopt_reports_the_task_stopped() {
    let running = snap::TaskState::Running {};
    let mut saved = saved_task("adopted", "{cmd: ['true']}", running);
    saved.pinned = true;
    // Pid 0 cannot be adopted.
    saved.process.instance = Some(snap::Instance {
      pid: 0,
      master_fd: -1,
      exit: None,
      stdout_eof: false,
      ready_sent: false,
      stop_sent: false,
      input: String::new(),
      log_path: None,
    });
    let registration = resumed(&saved);

    let mut kernel = Kernel::new();
    let pc = kernel.context();
    kernel
      .restore(2, vec![(Some(&saved), registration.into())])
      .unwrap();
    let kernel_task = tokio::spawn(kernel.run());

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
      let tasks = pc.list_tasks(TaskSelector::Id(TaskId(1))).await;
      let active = tasks[0].state.is_active();
      if !active {
        break;
      }
      assert!(Instant::now() < deadline, "task stayed active");
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Its exit is logged before the kernel hears of it.
    let tail = pc.logs().tail(&[TaskId(1)], usize::MAX, None);
    assert_eq!(kinds(&tail), [RecordKind::Exited(ExitInfo::error())]);

    pc.send(KernelCommand::Quit);
    tokio::time::timeout(Duration::from_secs(2), kernel_task)
      .await
      .expect("timed out waiting for kernel to quit")
      .unwrap();
  }

  /// What the task logged so far, once `done` says it's all there.
  async fn logged(
    pc: &TaskContext,
    id: TaskId,
    done: impl Fn(&crate::kernel::logs::Tail) -> bool,
  ) -> crate::kernel::logs::Tail {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
      let tail = pc.logs().tail(&[id], usize::MAX, None);
      if done(&tail) {
        return tail;
      }
      assert!(Instant::now() < deadline, "never logged it");
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  }

  fn kinds(tail: &crate::kernel::logs::Tail) -> Vec<RecordKind> {
    tail.records.iter().map(|r| r.kind.clone()).collect()
  }

  #[tokio::test]
  async fn a_task_logs_its_start_and_its_lines() {
    let kernel = Kernel::new();
    let pc = kernel.context();
    let id = spawn_process_task(
      &pc,
      "talker",
      r#"{cmd: [sh, -c, 'printf "one\ntwo\rTWO\nlast"; sleep 5']}"#,
    );
    pc.send(KernelCommand::Act(Verb::Start, TaskSelector::Id(id), None));
    let kernel_task = tokio::spawn(kernel.run());

    let tail = logged(&pc, id, |tail| !tail.open.is_empty()).await;
    let line = |text: &str| RecordKind::Line(text.to_string());
    assert_eq!(
      kinds(&tail),
      [RecordKind::Started, line("one"), line("TWO")]
    );
    assert_eq!(tail.open, [(id, "last".to_string())]);

    // A removed task's log goes with it.
    pc.send(KernelCommand::Remove(TaskSelector::Id(id), None));
    logged(&pc, id, |tail| tail.records.is_empty()).await;
    pc.send(KernelCommand::Quit);
    tokio::time::timeout(Duration::from_secs(2), kernel_task)
      .await
      .expect("timed out waiting for kernel to quit")
      .unwrap();
  }

  async fn state_of(pc: &TaskContext, id: TaskId) -> TaskState {
    pc.list_tasks(TaskSelector::Id(id)).await[0].state
  }

  #[tokio::test]
  async fn a_log_ready_check_sees_text_erased_in_place() {
    let kernel = Kernel::new();
    let pc = kernel.context();
    let id = spawn_process_task(
      &pc,
      "server",
      r#"{cmd: [sh, -c, 'printf "listening\r\033[Kwatching"; sleep 5'], ready: {log: listening}}"#,
    );
    pc.send(KernelCommand::Act(Verb::Start, TaskSelector::Id(id), None));
    let kernel_task = tokio::spawn(kernel.run());

    let deadline = Instant::now() + Duration::from_secs(2);
    while state_of(&pc, id).await != TaskState::Ready {
      assert!(Instant::now() < deadline, "the task never got ready");
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
    pc.send(KernelCommand::Remove(TaskSelector::Id(id), None));
    logged(&pc, id, |tail| tail.records.is_empty()).await;
    pc.send(KernelCommand::Quit);
    tokio::time::timeout(Duration::from_secs(2), kernel_task)
      .await
      .expect("timed out waiting for kernel to quit")
      .unwrap();
  }

  #[tokio::test]
  async fn a_panicking_task_is_reported_stopped() {
    let kernel = Kernel::new();
    let pc = kernel.context();
    let id = pc.alloc_id();
    let _ack = pc.register_task(TaskRegistration::async_task(
      id,
      TaskDef::default(),
      |_ctx, mut receiver| async move {
        let _ = receiver.recv().await;
        panic!("a bug in the task");
      },
    ));
    pc.send(KernelCommand::Act(Verb::Start, TaskSelector::Id(id), None));
    let kernel_task = tokio::spawn(kernel.run());

    let deadline = Instant::now() + Duration::from_secs(2);
    while state_of(&pc, id).await.is_active() {
      assert!(Instant::now() < deadline, "task stayed active");
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
      state_of(&pc, id).await,
      TaskState::Exited(ExitInfo::error())
    );
    kernel_task.abort();
  }

  /// A restored task runs its ready check only in `Running`, where the
  /// kernel waits for it; a `Ready` one stays ready without it. An older
  /// binary's saved line is checked when the task resumes.
  /// A task that says it is ready the way a systemd service does.
  #[tokio::test]
  async fn an_sd_notify_task_is_ready_when_it_says_so() {
    let python = std::process::Command::new("python3")
      .args(["-c", "import socket"])
      .output();
    if !python.is_ok_and(|output| output.status.success()) {
      eprintln!("no python3: skipped");
      return;
    }
    let dir = std::env::temp_dir()
      .join(format!("dekit_sd_notify_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("sd_notify.py");
    std::fs::write(
      &script,
      r"import os, socket, time
s = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
to = os.environ['NOTIFY_SOCKET']
s.sendto(b'STATUS=warming up\n', to)
s.sendto(b'READY=1\n', to)
time.sleep(60)
",
    )
    .unwrap();

    let kernel = Kernel::new();
    let pc = kernel.context();
    let id = spawn_process_task(
      &pc,
      "notified",
      &format!(
        "{{cmd: [python3, {}], ready: {{sd_notify: true}}}}",
        yaml_path(&script)
      ),
    );
    pc.send(KernelCommand::Act(Verb::Start, TaskSelector::Id(id), None));
    let kernel_task = tokio::spawn(kernel.run());

    let deadline = Instant::now() + Duration::from_secs(10);
    while state_of(&pc, id).await != TaskState::Ready {
      assert!(Instant::now() < deadline, "the task never got ready");
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let socket =
      crate::runner::lockfile::sd_notify_socket_path(None, id.0).unwrap();
    assert!(socket.exists());

    // No reaper runs in unit tests: the task is removed to let quit through.
    pc.send(KernelCommand::Remove(TaskSelector::Id(id), None));
    pc.send(KernelCommand::Quit);
    tokio::time::timeout(Duration::from_secs(2), kernel_task)
      .await
      .expect("timed out waiting for kernel to quit")
      .unwrap();
    // The task took its socket with it.
    let deadline = Instant::now() + Duration::from_secs(2);
    while socket.exists() {
      assert!(
        Instant::now() < deadline,
        "the sd_notify socket was left behind"
      );
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _ = std::fs::remove_dir_all(&dir);
  }

  #[tokio::test]
  async fn a_resumed_task_checks_ready_only_while_running() {
    let listeners: Vec<std::net::TcpListener> = (0..2)
      .map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap())
      .collect();
    let probe = |i: usize| {
      let addr = listeners[i].local_addr().unwrap();
      format!("{{cmd: ['true'], ready: {{tcp: '{addr}', interval: 10ms}}}}")
    };
    let cases = [
      ("was_ready", snap::TaskState::Ready {}, probe(0)),
      ("running", snap::TaskState::Running {}, probe(1)),
    ];
    let mut children = Vec::new();
    let mut tasks = Vec::new();
    for (i, (name, state, yaml)) in cases.into_iter().enumerate() {
      // A live child, and a pipe standing in for its PTY.
      let child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
      let mut fds = [0; 2];
      unsafe {
        assert_eq!(libc::pipe(fds.as_mut_ptr()), 0);
        libc::fcntl(fds[0], libc::F_SETFL, libc::O_NONBLOCK);
      }
      let mut saved = saved_task(name, &yaml, state);
      saved.id = i + 1;
      saved.pinned = true;
      saved.process.instance = Some(snap::Instance {
        pid: child.id(),
        master_fd: fds[0],
        exit: None,
        stdout_eof: false,
        ready_sent: false,
        stop_sent: false,
        input: String::new(),
        log_path: None,
      });
      children.push((child, fds[1]));
      tasks.push(saved);
    }
    let restored = tasks
      .iter()
      .map(|saved| (Some(saved), resumed(saved).into()))
      .collect();
    let mut kernel = Kernel::new();
    let pc = kernel.context();
    kernel.restore(tasks.len() + 1, restored).unwrap();
    let kernel_task = tokio::spawn(kernel.run());

    let deadline = Instant::now() + Duration::from_secs(2);
    while state_of(&pc, TaskId(2)).await != TaskState::Ready {
      assert!(Instant::now() < deadline, "the task never got ready");
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Many intervals, and still no check for the task that was ready.
    tokio::time::sleep(Duration::from_millis(200)).await;
    listeners[0].set_nonblocking(true).unwrap();
    assert!(listeners[0].accept().is_err(), "the ready task was checked");
    assert_eq!(state_of(&pc, TaskId(1)).await, TaskState::Ready);

    kernel_task.abort();
    for (mut child, fd) in children {
      let _ = child.kill();
      let _ = child.wait();
      unsafe { libc::close(fd) };
    }
  }

  async fn until(what: &str, mut check: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !check().await {
      assert!(Instant::now() < deadline, "timed out waiting for {what}");
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  }

  /// A program that reads nothing leaves its task free to answer.
  #[cfg(unix)]
  #[tokio::test]
  async fn a_program_that_reads_nothing_can_be_frozen() {
    let kernel = Kernel::new();
    let pc = kernel.context();
    let id = spawn_process_task(
      &pc,
      "deaf",
      "{cmd: [sh, -c, 'stty raw -echo; echo up; exec sleep 60'], \
       ready: {log: up}}",
    );
    pc.send(KernelCommand::Act(Verb::Start, TaskSelector::Id(id), None));
    let kernel_task = tokio::spawn(kernel.run());
    until("the start", async || {
      state_of(&pc, id).await == TaskState::Ready
    })
    .await;
    paste(&pc, id, "x".repeat(1 << 20));
    let (tx, rx) = tokio::sync::oneshot::channel();
    pc.send(KernelCommand::Freeze(tx));
    let snapshot = tokio::time::timeout(Duration::from_secs(5), rx).await;
    let snapshot = snapshot.expect("no answer").unwrap().unwrap();
    let instance = snapshot.tasks[0].process.instance.as_ref().unwrap();
    // What it did not take goes on to the next image.
    assert!(!instance.input.is_empty());
    kernel_task.abort();
  }

  fn paste(pc: &TaskContext, to: TaskId, text: String) {
    let input = TaskScreenCmd::Input {
      observer: crate::task::task_screen::ObserverId::new(),
      event: crate::term::TermEvent::Paste(text),
    };
    pc.send_msg(to, input);
  }

  /// What a program reads slowly all gets there, in order, while its
  /// output is read.
  #[cfg(unix)]
  #[tokio::test]
  async fn a_long_paste_gets_there_whole() {
    let kernel = Kernel::new();
    let pc = kernel.context();
    let id = spawn_process_task(
      &pc,
      "slow",
      "{cmd: [sh, -c, 'stty raw -echo; echo up; \
       head -c 30000 | tee /dev/stderr | { sum=$(cksum); echo; \
       echo \"$sum\"; }'], ready: {log: up}}",
    );
    pc.send(KernelCommand::Act(Verb::Start, TaskSelector::Id(id), None));
    let kernel_task = tokio::spawn(kernel.run());
    until("the start", async || {
      state_of(&pc, id).await == TaskState::Ready
    })
    .await;
    paste(&pc, id, "0123456789".repeat(3_000));
    let expected = std::process::Command::new("sh")
      .args(["-c", "yes 0123456789 | tr -d '\\n' | head -c 30000 | cksum"])
      .output()
      .unwrap();
    let expected = String::from_utf8(expected.stdout).unwrap();
    until("the checksum", async || {
      let tail = pc.logs().tail(&[id], usize::MAX, None);
      kinds(&tail).iter().any(|kind| match kind {
        RecordKind::Line(line) => line.ends_with(expected.trim()),
        RecordKind::Started | RecordKind::Exited(_) => false,
      })
    })
    .await;
    kernel_task.abort();
  }

  /// A process still there when the kernel gives up on its stop is let go
  /// of by the next start, which is a run of its own. (Nothing reaps here,
  /// so no exit is ever heard of.)
  #[cfg(unix)]
  #[tokio::test(start_paused = true)]
  async fn a_start_after_a_given_up_stop_starts() {
    let kernel = Kernel::new();
    let pc = kernel.context();
    let id = spawn_process_task(&pc, "a", "{cmd: [sleep, '60']}");
    let kernel_task = tokio::spawn(kernel.run());
    for verb in [Verb::Start, Verb::Restart] {
      pc.send(KernelCommand::Act(verb, TaskSelector::Id(id), None));
    }
    let starts = || {
      let tail = pc.logs().tail(&[id], usize::MAX, None);
      let started = |kind: &&RecordKind| **kind == RecordKind::Started;
      kinds(&tail).iter().filter(started).count()
    };
    let waited = tokio::time::Instant::now();
    while starts() < 2 {
      assert!(waited.elapsed() < Duration::from_secs(60), "never started");
      tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(state_of(&pc, id).await, TaskState::Ready);
    kernel_task.abort();
  }

  /// A log that takes nothing holds up the program, not its task.
  #[cfg(unix)]
  #[tokio::test]
  async fn a_stuck_log_leaves_the_task_free() {
    use std::os::unix::fs::OpenOptionsExt as _;
    let fifo = std::env::temp_dir()
      .join(format!("dekit_stuck_log_{}", std::process::id()));
    let _ = std::fs::remove_file(&fifo);
    let made = std::process::Command::new("mkfifo").arg(&fifo).status();
    assert!(made.unwrap().success());
    // Opening the log is stuck in a thread, which the runtime waits for: a
    // reader lets it go.
    let _reader = scopeguard::guard(fifo.clone(), |fifo| {
      let _ = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&fifo);
      let _ = std::fs::remove_file(&fifo);
    });
    let kernel = Kernel::new();
    let pc = kernel.context();
    // Long lines, so that the kept records do not run out of room, and stop
    // growing, before the log does.
    let id = spawn_process_task(
      &pc,
      "talker",
      &format!(
        "{{cmd: ['yes', '{}'], log: {{file: {}}}}}",
        "x".repeat(500),
        yaml_path(&fifo)
      ),
    );
    pc.send(KernelCommand::Act(Verb::Start, TaskSelector::Id(id), None));
    let kernel_task = tokio::spawn(kernel.run());
    let lines = || pc.logs().tail(&[id], usize::MAX, None).records.len();
    // It goes on until the log is full, and then waits.
    until("the log to fill", async || {
      let before = lines();
      tokio::time::sleep(Duration::from_millis(200)).await;
      before > 1 && lines() == before
    })
    .await;
    let (tx, rx) = tokio::sync::oneshot::channel();
    pc.send(KernelCommand::Freeze(tx));
    let snapshot = tokio::time::timeout(LOG_FLUSH * 2, rx).await;
    assert!(snapshot.expect("no answer").unwrap().is_ok());
    kernel_task.abort();
  }
}
