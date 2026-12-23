use std::{
  collections::HashMap,
  path::PathBuf,
  sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
  },
};

use futures::future::BoxFuture;
use serde_json::Value;
use tokio::{
  sync::{
    mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
    oneshot,
  },
  task::JoinSet,
};

use crate::project::Project;
use crate::{
  command::{CommandError, CommandResult, execute},
  config::{
    config::Config,
    hook::{Hook, watch_idle},
  },
  dekit::{
    attach::{self, Attachment, Views, attach_session},
    logs::{LogsParams, logs, logs_session},
    wait::{WaitParams, wait_session},
    watch::watch_session,
  },
  kernel::{
    kernel::{Kernel, SaveFn},
    kernel_message::{
      KernelCommand, KernelSnapshot, MoveError, RegisterError, ScreenHandle,
      TaskContext, TaskDescription, TaskExplain, TaskInfo, TaskSelector,
    },
    task::{RunEnd, StateReason, TaskKind, TaskState},
  },
  protocol::{
    ActResult, ConnReceiver, ConnSender, CtlMsg, QuitResult, RpcError,
    RpcRequest, RpcState, RpcTaskInfo, RpcWhy, RpcWhyDep, ScreenResult,
    TaskListResult, codes,
    ctl::Hello,
    ok_result,
    rpc::{DefaultsResult, RpcExitCause, RpcRunEnd, UpgradeResult},
    server_hello,
  },
  runner::{
    RunnerSpec, atomic_write_with,
    lockfile::{self, RunnerPaths},
    socket::{ServerSocket, bind_server_socket},
  },
  target::Target,
  task::config_tasks::{
    added_defaults, register_idle_config_tasks, register_saved_tasks,
  },
  upgrade::snapshot as snap,
};

pub struct RunnerHandle {
  pub spec: RunnerSpec,
  pub paths: RunnerPaths,
  pub lock_fd: i32,
  pub live_fd: i32,
  pub listener_fd: i32,
  pub started_at: u64,
  /// The `--log-level` it was started with, passed on to the next image.
  pub log_level: Option<String>,
  pub upgrading: AtomicBool,
}

/// What every served connection shares.
pub struct ServerCtx {
  pub pc: TaskContext,
  pub project: Arc<Project>,
  pub connections: Connections,
  /// The named attach sessions.
  pub views: Views,
  /// None when serving in-process (tests): no upgrade possible.
  pub runner: Option<RunnerHandle>,
  /// The kernel's `quitting`: true once the runner is on its way down.
  pub quitting: tokio::sync::watch::Receiver<bool>,
}

impl ServerCtx {
  /// Serving in-process with no runner identity (tests, legacy `--ctl`).
  pub fn local(pc: TaskContext, config: Arc<Config>) -> Arc<Self> {
    Arc::new(ServerCtx {
      pc,
      project: Project::new(config),
      connections: Connections::default(),
      views: Views::default(),
      runner: None,
      quitting: tokio::sync::watch::channel(false).1,
    })
  }
}

/// A connection a session (`wait`, `logs` with `follow`) took over.
pub struct SessionConn {
  pub reg: ConnReg,
  pub fd: Option<i32>,
  pub hello: Hello,
  pub sender: ConnSender,
  pub receiver: ConnReceiver,
}

pub enum ConnCtl {
  /// Stop reading and writing, answer with the connection's snapshot
  /// (None: it cannot be carried across), then wait for `Thaw` or the
  /// exec. Answered at once: a connection never waits on its client
  /// outside its select loop.
  Freeze(oneshot::Sender<Option<snap::Connection>>),
  Thaw,
  /// The runner is exiting: write what is owed, then end.
  Close,
}

/// Paused while connections are frozen, so none starts unfrozen; new
/// clients wait in the listener backlog.
enum AcceptCtl {
  /// Acknowledged once every connection accepted so far is registered.
  Pause(oneshot::Sender<()>),
  Resume,
}

/// Every live connection, so an upgrade can freeze them all.
#[derive(Default)]
pub struct Connections {
  inner: Mutex<HashMap<u64, UnboundedSender<ConnCtl>>>,
  next: AtomicU64,
  /// Told when the last connection unregisters.
  emptied: tokio::sync::Notify,
  /// The accept loop, while one runs.
  accept: Mutex<Option<UnboundedSender<AcceptCtl>>>,
}

pub struct ConnReg {
  pub ctl: UnboundedReceiver<ConnCtl>,
  id: u64,
  ctx: Arc<ServerCtx>,
}

impl Drop for ConnReg {
  fn drop(&mut self) {
    let connections = &self.ctx.connections;
    if let Ok(mut map) = connections.inner.lock() {
      map.remove(&self.id);
      if map.is_empty() {
        connections.emptied.notify_one();
      }
    }
  }
}

impl Connections {
  pub fn register(ctx: &Arc<ServerCtx>) -> ConnReg {
    let (tx, rx) = unbounded_channel();
    let id = ctx.connections.next.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut map) = ctx.connections.inner.lock() {
      map.insert(id, tx);
    }
    ConnReg {
      ctl: rx,
      id,
      ctx: ctx.clone(),
    }
  }

  /// Pauses accepting, then asks every connection to freeze.
  pub async fn freeze_all(
    &self,
  ) -> Vec<oneshot::Receiver<Option<snap::Connection>>> {
    let accept = self.accept.lock().ok().and_then(|accept| accept.clone());
    if let Some(accept) = accept {
      let (tx, rx) = oneshot::channel();
      if accept.send(AcceptCtl::Pause(tx)).is_ok() {
        let _ = rx.await;
      }
    }
    let mut replies = Vec::new();
    if let Ok(map) = self.inner.lock() {
      for sender in map.values() {
        let (tx, rx) = oneshot::channel();
        if sender.send(ConnCtl::Freeze(tx)).is_ok() {
          replies.push(rx);
        }
      }
    }
    replies
  }

  /// Has every connection write what it owes and end, giving them
  /// `within` in all: a verdict or a bye sent as the runner stops then
  /// reaches its client.
  pub async fn close_all(&self, within: std::time::Duration) {
    if let Ok(map) = self.inner.lock() {
      for sender in map.values() {
        let _ = sender.send(ConnCtl::Close);
      }
    }
    let emptied = async {
      // A connection that goes between the check and the wait leaves
      // the permit the wait takes.
      while self.inner.lock().is_ok_and(|map| !map.is_empty()) {
        self.emptied.notified().await;
      }
    };
    let _ = tokio::time::timeout(within, emptied).await;
  }

  pub fn thaw_all(&self) {
    if let Ok(map) = self.inner.lock() {
      for sender in map.values() {
        let _ = sender.send(ConnCtl::Thaw);
      }
    }
    if let Ok(accept) = self.accept.lock()
      && let Some(accept) = accept.as_ref()
    {
      let _ = accept.send(AcceptCtl::Resume);
    }
  }
}

pub fn snapshot_hello(hello: &Hello) -> snap::Hello {
  snap::Hello {
    protocol: hello.protocol,
    version: hello.version.clone(),
    app: hello.app.clone(),
    features: hello.features.clone(),
  }
}

pub fn hello_from_snapshot(hello: &snap::Hello) -> Hello {
  Hello {
    protocol: hello.protocol,
    version: hello.version.clone(),
    app: hello.app.clone(),
    features: hello.features.clone(),
  }
}

/// What a frozen connection hands the snapshot: nothing, when it has no
/// fd to inherit.
pub fn carried(
  fd: Option<i32>,
  hello: Option<&Hello>,
  buffered_input: &[u8],
  sender: &ConnSender,
  kind: snap::ConnectionKind,
) -> Option<snap::Connection> {
  Some(snap::Connection {
    fd: fd?,
    hello: hello.map(snapshot_hello),
    buffered_input: snap::to_base64(buffered_input),
    buffered_output: snap::to_base64(sender.pending()),
    kind,
  })
}

/// A connection inherited across an upgrade.
pub struct Resumed {
  /// None: frozen before the client's hello arrived.
  pub hello: Option<Hello>,
  pub pending_upgrade: Option<u64>,
}

pub async fn run_server(
  runner: RunnerSpec,
  log_level: Option<&str>,
) -> anyhow::Result<()> {
  let lock_guard = lockfile::create_lock_file(&runner)?;
  let result = run_locked(&runner, log_level, &lock_guard).await;
  if let Err(error) = &result {
    lock_guard.publish_error(error);
  }
  result
}

async fn run_locked(
  runner: &RunnerSpec,
  log_level: Option<&str>,
  lock_guard: &lockfile::LockFileGuard,
) -> anyhow::Result<()> {
  let working_dir = runner.root.clone();
  let config = Config::load_blocking(runner).await?;
  let config = Arc::new(config);
  let project = Project::new(config.clone());

  let _logger = init_logging(&config, log_level, &working_dir)?;

  // Visible when running in the foreground; detached runners surface
  // these through the published record instead.
  crate::dekit::main::print_warnings(&config.warnings);

  log::info!("Lock file created for directory: {}", working_dir.display());

  let mut warnings = config.warnings.clone();
  let (old_save, saved) = read_saved(runner, &mut warnings)?;
  let old_save = Arc::new(Mutex::new(old_save));
  #[cfg(unix)]
  crate::process::unix_processes_waiter::UnixProcessesWaiter::init()?;
  let mut kernel = Kernel::new();
  let save = save_on_quit(runner, project.clone());
  kernel.save_on_quit(save_over(old_save.clone(), save));
  let pc = kernel.context();
  let socket_path = lock_guard.socket_path().to_path_buf();
  let quitting = kernel.quitting();
  let kernel_handle = tokio::spawn(kernel.run());

  // Watch before any task exists so the first start→exit fires the hook.
  if let Some(hook) = config.on_idle.clone() {
    watch_idle(&pc, &config, TaskSelector::all(), hook, None);
  }

  let bootstrap = async {
    let (restored, base) = register_tasks(&config, &pc, &saved).await?;
    warnings.extend(restored);
    if let Some(base) = base {
      project.set_base(base);
    }
    if let Some(hook) = &config.on_init {
      let Hook::Command(command) = hook else {
        anyhow::bail!("dekit on_init hook is not a command")
      };
      execute(&pc, &config, command).await?;
    }
    let socket = bind_server_socket(&socket_path).await?;
    lock_guard.publish(runner, &warnings)?;
    // Only now: a start that fails leaves the save to the next one.
    clear_old_save(&old_save);
    // Best effort, off the path to the first accept.
    let recent = runner.clone();
    tokio::task::spawn_blocking(move || crate::runner::recent::touch(&recent));
    log::info!("Server is listening.");
    anyhow::Ok(socket)
  }
  .await;
  let server_socket = match bootstrap {
    Ok(socket) => socket,
    Err(err) => {
      // It never came up: what the next start goes by stays as it was.
      pc.send(KernelCommand::QuitWithoutSave);
      let _ = kernel_handle.await;
      #[cfg(unix)]
      crate::process::unix_processes_waiter::UnixProcessesWaiter::uninit()?;
      return Err(err);
    }
  };

  let ctx = Arc::new(ServerCtx {
    pc,
    project,
    connections: Connections::default(),
    views: Views::default(),
    runner: Some(runner_handle(runner, lock_guard, &server_socket, log_level)),
    quitting,
  });
  serve(ctx, server_socket, kernel_handle, Vec::new()).await
}

/// What a quitting runner writes for its next start: every task and its
/// screen, with no descriptor, child, or client in it since nothing of
/// the process survives. The next start restores the tasks idle around
/// their screens; `up` starts the ones that were started.
pub fn save_on_quit(runner: &RunnerSpec, project: Arc<Project>) -> SaveFn {
  let runner = runner.clone();
  Box::new(move |kernel: KernelSnapshot| {
    let path = lockfile::saved_path(&runner).map_err(|err| err.to_string())?;
    let mut snapshot = snap::Snapshot::new(&runner, kernel, &project.base());
    for task in &mut snapshot.tasks {
      let snap::ProcessTask {
        sd_notify,
        instance,
        screen: _,
      } = &mut task.process;
      (*sd_notify, *instance) = (None, None);
    }
    if let Some(dir) = path.parent() {
      std::fs::create_dir_all(dir).map_err(|err| err.to_string())?;
    }
    atomic_write_with(&path, |out| snap::encode(&snapshot, out))
      .map_err(|err| format!("cannot write {}: {err}", path.display()))?;
    log::info!("Saved the tasks into {}", path.display());
    Ok(())
  })
}

/// The file the last quit saved into. It stays as it is until this runner
/// is up, or saves.
struct OldSave {
  path: PathBuf,
  readable: bool,
}

impl OldSave {
  /// Where one that can't be read goes: what was set here is in it, for
  /// whoever can.
  fn aside(&self) -> PathBuf {
    self.path.with_extension("json.old")
  }

  fn set_aside(&self) -> Result<(), String> {
    std::fs::rename(&self.path, self.aside())
      .map_err(|err| format!("cannot move {}: {err}", self.path.display()))
  }

  fn remove(&self) -> Result<(), String> {
    std::fs::remove_file(&self.path)
      .map_err(|err| format!("cannot remove {}: {err}", self.path.display()))
  }
}

/// The old save, until it is gone. Locked while this runner writes its own
/// to the same path, so that `clear_old_save` never removes that one.
type OldSaveSlot = Arc<Mutex<Option<OldSave>>>;

/// What the last quit wrote for `runner`, if it did. What can't be read is
/// a warning rather than keep the runner from starting.
fn read_saved(
  runner: &RunnerSpec,
  warnings: &mut Vec<String>,
) -> anyhow::Result<(Option<OldSave>, Option<snap::Snapshot>)> {
  let path = lockfile::saved_path(runner)?;
  let bytes = match std::fs::read(&path) {
    Ok(bytes) => bytes,
    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
      return Ok((None, None));
    }
    Err(err) => anyhow::bail!("reading {}: {err}", path.display()),
  };
  let snapshot = snap::decode(&bytes);
  let readable = snapshot.is_ok();
  let old = OldSave { path, readable };
  if let Err(err) = &snapshot {
    warnings.push(format!(
      "can't read the saved tasks, now in {}: {err:#}",
      old.aside().display()
    ));
  }
  Ok((Some(old), snapshot.ok()))
}

/// The runner is up: the next start is not to go by the old save.
fn clear_old_save(slot: &OldSaveSlot) {
  let mut slot = slot.lock().unwrap();
  let cleared = match &*slot {
    Some(old) if old.readable => old.remove(),
    Some(old) => old.set_aside(),
    None => Ok(()),
  };
  match cleared {
    Ok(()) => *slot = None,
    Err(err) => log::warn!("The old save stays: {err}"),
  }
}

/// `save`, in place of the old save if that is still there: one that can't
/// be read is set aside first, or nothing is saved.
fn save_over(slot: OldSaveSlot, mut save: SaveFn) -> SaveFn {
  Box::new(move |snapshot| {
    let mut slot = slot.lock().unwrap();
    if let Some(old) = &*slot
      && !old.readable
    {
      old.set_aside()?;
      *slot = None;
    }
    save(snapshot)?;
    *slot = None;
    Ok(())
  })
}

/// The config tasks, or the tasks the last quit saved, as it saved them,
/// with the config entries that load had.
async fn register_tasks(
  config: &Config,
  pc: &TaskContext,
  saved: &Option<snap::Snapshot>,
) -> anyhow::Result<(Vec<String>, Option<crate::spec::Base>)> {
  let Some(saved) = saved else {
    register_idle_config_tasks(config, pc).await?;
    return Ok((Vec::new(), None));
  };
  log::info!("Restoring the saved tasks");
  let (warnings, base) = register_saved_tasks(config, pc, saved).await?;
  Ok((warnings, Some(base)))
}

pub fn init_logging(
  config: &Config,
  log_level: Option<&str>,
  working_dir: &std::path::Path,
) -> anyhow::Result<Option<crate::logging::LoggerHandle>> {
  crate::logging::init(crate::logging::Config {
    binary: "dekit",
    cli_level: log_level,
    log_env: "DEKIT_LOG",
    file_env: "DEKIT_LOG_FILE",
    config_level: config.log.level.as_deref(),
    config_file: config.log.file.as_deref(),
    default_dir: Some(working_dir),
  })
}

pub fn runner_handle(
  runner: &RunnerSpec,
  lock_guard: &lockfile::LockFileGuard,
  socket: &ServerSocket,
  log_level: Option<&str>,
) -> RunnerHandle {
  #[cfg(unix)]
  let (lock_fd, live_fd) = lock_guard.fds();
  #[cfg(not(unix))]
  let (lock_fd, live_fd) = (-1, -1);
  RunnerHandle {
    spec: runner.clone(),
    paths: lock_guard.paths().clone(),
    lock_fd,
    live_fd,
    listener_fd: socket.raw_fd().unwrap_or(-1),
    started_at: lock_guard.started_at(),
    log_level: log_level.map(str::to_string),
    upgrading: AtomicBool::new(false),
  }
}

/// Accepts clients until the kernel stops. `carried` are the connections
/// an upgrade carried across, already registered: they start once the
/// acceptor can be paused, so a freeze one of them asks for at once still
/// holds new clients back.
pub async fn serve(
  ctx: Arc<ServerCtx>,
  mut server_socket: ServerSocket,
  kernel_handle: tokio::task::JoinHandle<()>,
  carried: Vec<BoxFuture<'static, ()>>,
) -> anyhow::Result<()> {
  let mut quitting = ctx.quitting.clone();
  let (accept_tx, mut accept_rx) = unbounded_channel();
  if let Ok(mut accept) = ctx.connections.accept.lock() {
    *accept = Some(accept_tx);
  }
  let accept_ctx = ctx.clone();
  let accept_handle = tokio::spawn(async move {
    log::debug!("Waiting for clients...");
    let mut paused = false;
    // Off for a kernel that can no longer say: one that has ended, or
    // none (in-process serving).
    let mut watching = true;
    loop {
      tokio::select! {
        biased;
        // A client that came now would be dropped as the runner stops.
        // Refused instead, it waits for the runner to go and starts the
        // next one.
        quit = quitting.wait_for(|quitting| *quitting), if watching => {
          match quit {
            Ok(_) => {
              log::debug!("Quitting: no more clients.");
              break;
            }
            Err(_) => watching = false,
          }
        }
        ctl = accept_rx.recv() => match ctl {
          Some(AcceptCtl::Pause(ack)) => {
            paused = true;
            let _ = ack.send(());
          }
          Some(AcceptCtl::Resume) => paused = false,
          None => break,
        },
        accepted = server_socket.accept(), if !paused => match accepted {
          Ok(accepted) => {
            // Registered before its task runs, so a freeze from here on
            // reaches it.
            let reg = Connections::register(&accept_ctx);
            tokio::spawn(dispatch_connection(
              accept_ctx.clone(),
              reg,
              accepted.sender,
              accepted.receiver,
              accepted.fd,
              None,
            ));
          }
          Err(err) => {
            log::debug!("Server socket accept error: {}", err);
            break;
          }
        },
      }
    }
  });
  for connection in carried {
    tokio::spawn(connection);
  }
  #[cfg(unix)]
  if ctx.runner.is_some() {
    tokio::spawn(refresh_files(ctx.clone()));
  }

  let kernel_result = kernel_handle.await;
  if let Ok(mut accept) = ctx.connections.accept.lock() {
    accept.take();
  }
  let _ = accept_handle.await;
  kernel_result?;
  // The kernel's last steps may have ended sessions; what they owe their
  // clients is still to be written.
  ctx
    .connections
    .close_all(std::time::Duration::from_millis(500))
    .await;

  #[cfg(unix)]
  crate::process::unix_processes_waiter::UnixProcessesWaiter::uninit()?;

  Ok(())
}

/// Keeps the runner's files in the runtime dir for as long as it runs
/// (see `lockfile::refresh`).
#[cfg(unix)]
async fn refresh_files(ctx: Arc<ServerCtx>) {
  let Some(runner) = &ctx.runner else { return };
  let mut every = tokio::time::interval(lockfile::REFRESH_EVERY);
  every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
  // The first tick is now, right after the record was published.
  every.tick().await;
  loop {
    every.tick().await;
    let record = || {
      let warnings = &ctx.project.config().warnings;
      lockfile::record(&runner.paths, &runner.spec, runner.started_at, warnings)
    };
    match lockfile::refresh(
      &runner.paths,
      runner.lock_fd,
      runner.live_fd,
      record,
    ) {
      Ok(true) => log::warn!("Wrote the runner record again: it was swept."),
      Ok(false) => (),
      Err(err) => log::warn!("Could not refresh the runner files: {err:#}"),
    }
  }
}

/// Serves a registered connection: the hello exchange, then any number
/// of concurrent requests answered as they finish, until the client hangs
/// up or an `attach` takes the connection over. Nothing waits on the
/// client outside the select, so a freeze is answered at any point, the
/// hello exchange included: what was read but not handled and what was
/// queued but not written travel in the snapshot. A resumed connection
/// first answers the upgrade it was waiting on.
pub async fn dispatch_connection(
  ctx: Arc<ServerCtx>,
  mut reg: ConnReg,
  mut sender: ConnSender,
  mut receiver: ConnReceiver,
  fd: Option<i32>,
  resumed: Option<Resumed>,
) {
  let mut hello = None;
  if let Some(resumed) = resumed {
    hello = resumed.hello;
    if let Some(id) = resumed.pending_upgrade
      && sender.queue_ctl(CtlMsg::ok(id, upgrade_result())).is_err()
    {
      return;
    }
  }

  let mut replies: JoinSet<CtlMsg> = JoinSet::new();
  let mut frozen = false;
  // The client left or was refused: only what is owed remains.
  let mut closing = false;
  // An `upgrade` in flight: its request id and where its failure lands.
  let mut upgrade: Option<(u64, oneshot::Receiver<RpcError>)> = None;
  while !(closing && replies.is_empty()) {
    let upgrade_failed = async {
      match upgrade.as_mut() {
        Some((_, rx)) => rx.await,
        None => std::future::pending().await,
      }
    };
    tokio::select! {
      // Nothing is read while output is owed: a client that stops
      // reading is not read either.
      msg = receiver.recv_ctl(), if !frozen && !closing && sender.pending().is_empty() => {
        let msg = match msg {
          Ok(msg) => msg,
          Err(err) => {
            log::debug!("Client connection closed: {err}");
            closing = true;
            continue;
          }
        };
        if hello.is_none() {
          match msg {
            CtlMsg::Hello(client) => match server_hello(&client) {
              Ok(ours) => {
                if sender.queue_ctl(CtlMsg::Hello(ours)).is_err() {
                  return;
                }
                hello = Some(client);
              }
              Err(bye) => {
                log::debug!("Refusing client: {}", bye.message);
                if sender.queue_ctl(CtlMsg::Bye(*bye)).is_err() {
                  return;
                }
                closing = true;
              }
            },
            msg => {
              log::debug!("Expected hello from client, got {msg:?}");
              closing = true;
            }
          }
          continue;
        }
        let request = match msg {
          CtlMsg::Request(request) => request,
          msg => {
            log::debug!("Ignoring client message {msg:?}");
            continue;
          }
        };
        match RpcRequest::from_wire(&request.method, request.params) {
          Ok(RpcRequest::Attach {
            target,
            geometry,
            until_exit,
            caps,
            name,
            stay,
          }) => {
            // Earlier requests are answered before the screen stream
            // starts; handlers never wait on the client.
            while let Some(reply) = replies.join_next().await {
              if let Ok(reply) = reply && sender.queue_ctl(reply).is_err() {
                return;
              }
            }
            let Some(client) = hello else {
              return;
            };
            attach_session(
              &ctx,
              SessionConn {
                reg,
                fd,
                hello: client,
                sender,
                receiver,
              },
              request.id,
              target,
              Attachment {
                geometry: geometry.geometry(),
                until_exit,
                caps,
                name,
                stay,
              },
            )
            .await;
            return;
          }
          Ok(RpcRequest::Wait {
            target,
            command,
            wait_for,
            timeout_ms,
          }) => {
            // Earlier requests are answered before the wait's events
            // start, as for an attach.
            while let Some(reply) = replies.join_next().await {
              if let Ok(reply) = reply && sender.queue_ctl(reply).is_err() {
                return;
              }
            }
            let Some(client) = hello else {
              return;
            };
            wait_session(
              &ctx,
              SessionConn {
                reg,
                fd,
                hello: client,
                sender,
                receiver,
              },
              request.id,
              WaitParams {
                target,
                command,
                wait_for,
                timeout_ms,
              },
            )
            .await;
            return;
          }
          Ok(RpcRequest::Logs {
            targets,
            follow: true,
            lines,
            since_ms,
            after_seq,
          }) => {
            // Earlier requests are answered before the records start, as
            // for a wait.
            while let Some(reply) = replies.join_next().await {
              if let Ok(reply) = reply && sender.queue_ctl(reply).is_err() {
                return;
              }
            }
            let Some(client) = hello else {
              return;
            };
            logs_session(
              &ctx,
              SessionConn {
                reg,
                fd,
                hello: client,
                sender,
                receiver,
              },
              request.id,
              LogsParams {
                targets,
                lines,
                since_ms,
                after_seq,
              },
            )
            .await;
            return;
          }
          Ok(RpcRequest::Upgrade { binary }) => {
            if upgrade.is_some() {
              let error = RpcError::new(codes::BUSY, "an upgrade is in progress");
              if sender.queue_ctl(CtlMsg::err(request.id, error)).is_err() {
                return;
              }
              continue;
            }
            let (tx, rx) = oneshot::channel();
            upgrade = Some((request.id, rx));
            let ctx = ctx.clone();
            tokio::spawn(async move {
              let error = crate::upgrade::upgrade(ctx, binary).await;
              let _ = tx.send(error);
            });
          }
          Ok(RpcRequest::Watch { target }) => {
            // Earlier requests are answered before the events start, as
            // for a wait.
            while let Some(reply) = replies.join_next().await {
              if let Ok(reply) = reply && sender.queue_ctl(reply).is_err() {
                return;
              }
            }
            let Some(client) = hello else {
              return;
            };
            watch_session(
              &ctx,
              SessionConn {
                reg,
                fd,
                hello: client,
                sender,
                receiver,
              },
              request.id,
              target,
            )
            .await;
            return;
          }
          Ok(req) => {
            let (ctx, id) = (ctx.clone(), request.id);
            replies.spawn(async move {
              match handle_rpc(&ctx, req).await {
                Ok(result) => CtlMsg::ok(id, result),
                Err(error) => CtlMsg::err(id, error),
              }
            });
          }
          Err(error) => {
            if sender.queue_ctl(CtlMsg::err(request.id, error)).is_err() {
              return;
            }
          }
        }
      }
      Some(reply) = replies.join_next(), if !replies.is_empty() => {
        if let Ok(reply) = reply && sender.queue_ctl(reply).is_err() {
          return;
        }
      }
      error = upgrade_failed, if !frozen => {
        let (id, _) = upgrade.take().expect("upgrade in flight");
        let error = error.unwrap_or_else(|_| RpcError::internal("upgrade task ended"));
        if sender.queue_ctl(CtlMsg::err(id, error)).is_err() {
          return;
        }
      }
      written = sender.flush(), if !frozen && !sender.pending().is_empty() => {
        if let Err(err) = written {
          log::debug!("Client connection closed: {err}");
          return;
        }
      }
      ctl = reg.ctl.recv() => match ctl {
        Some(ConnCtl::Freeze(reply)) => {
          // Handlers never wait on the client, so this ends promptly.
          while let Some(done) = replies.join_next().await {
            if let Ok(done) = done && sender.queue_ctl(done).is_err() {
              return;
            }
          }
          frozen = true;
          let kind = snap::ConnectionKind::Rpc {
            pending_upgrade: upgrade.as_ref().map(|(id, _)| *id),
          };
          let _ = reply.send(carried(fd, hello.as_ref(), receiver.buffered(), &sender, kind));
        }
        Some(ConnCtl::Thaw) => frozen = false,
        Some(ConnCtl::Close) => closing = true,
        None => break,
      }
    }
  }
  finish(
    &mut sender,
    &mut reg.ctl,
    fd,
    hello.as_ref(),
    receiver.buffered(),
  )
  .await;
}

/// Writes what a connection still owes before it ends, still answering
/// a freeze: the rest is then carried and written by the next image.
pub async fn finish(
  sender: &mut ConnSender,
  ctl: &mut UnboundedReceiver<ConnCtl>,
  fd: Option<i32>,
  hello: Option<&Hello>,
  buffered_input: &[u8],
) {
  let mut frozen = false;
  while !sender.pending().is_empty() {
    tokio::select! {
      written = sender.flush(), if !frozen => {
        if written.is_err() {
          return;
        }
      }
      msg = ctl.recv() => match msg {
        Some(ConnCtl::Freeze(reply)) => {
          frozen = true;
          let kind = snap::ConnectionKind::Rpc { pending_upgrade: None };
          let _ = reply.send(carried(fd, hello, buffered_input, sender, kind));
        }
        Some(ConnCtl::Thaw) => frozen = false,
        // Already writing what is owed.
        Some(ConnCtl::Close) => (),
        None => return,
      },
    }
  }
}

/// A server-to-client event of a session.
pub(crate) fn event<T: serde::Serialize>(name: &str, params: &T) -> CtlMsg {
  CtlMsg::Event(crate::protocol::Event {
    name: name.to_string(),
    params: serde_json::to_value(params).expect("event params serialize"),
  })
}

pub fn upgrade_result() -> Value {
  let result = UpgradeResult {
    version: env!("CARGO_PKG_VERSION").to_string(),
  };
  serde_json::to_value(result).unwrap_or_default()
}

pub(crate) fn task_state(
  state: TaskState,
  reason: Option<StateReason>,
  wanted: bool,
  live: bool,
) -> RpcState {
  let (token, info) = match state {
    TaskState::Idle => ("idle", None),
    TaskState::Starting => ("starting", None),
    TaskState::Running => ("running", None),
    TaskState::Ready => ("ready", None),
    TaskState::Stopping => ("stopping", None),
    TaskState::Backoff(info) => ("backoff", Some(info)),
    TaskState::Done(info) => ("done", Some(info)),
    TaskState::Exited(info) => ("exited", Some(info)),
  };
  RpcState {
    state: token.to_string(),
    exit_code: info.and_then(|i| i.code),
    signal: info.and_then(|i| i.signal),
    reason: reason.map(|reason| {
      match reason {
        StateReason::ReadyTimeout => "ready_timeout",
        StateReason::KillTimeout => "kill_timeout",
      }
      .to_string()
    }),
    wanted,
    live,
  }
}

pub(crate) fn rpc_task_info(task: &TaskInfo) -> RpcTaskInfo {
  RpcTaskInfo {
    id: task.id,
    path: task.name(),
    label: task.label.clone(),
    kind: Some(
      match task.kind {
        TaskKind::Service => "service",
        TaskKind::Job => "job",
      }
      .to_string(),
    ),
    state: task_state(task.state, task.reason, task.wanted, task.live),
    spec: None,
    changes: None,
    base: None,
    origin: None,
    progress: task
      .vt
      .as_ref()
      .and_then(|vt| vt.load().progress)
      .map(Into::into),
    run: task.runs,
    last: task.last.map(rpc_run_end),
  }
}

pub(crate) fn rpc_run_end(end: RunEnd) -> RpcRunEnd {
  let cause = match (end.asked, end.info.ready_timeout) {
    (true, _) => Some(RpcExitCause::Stop),
    (false, true) => Some(RpcExitCause::ReadyTimeout),
    (false, false) => None,
  };
  RpcRunEnd {
    run: end.run,
    exit_code: end.info.code,
    signal: end.info.signal,
    cause,
  }
}

/// A task's task-info with its definition.
pub(crate) fn rpc_task_described(task: &TaskDescription) -> RpcTaskInfo {
  let changed = task.def.as_ref().filter(|def| !def.here().is_empty());
  RpcTaskInfo {
    spec: task.def.as_ref().map(|def| def.flat().entry()),
    changes: changed.map(|def| def.here().changes()),
    base: changed.map(|def| def.base().entry()),
    origin: task.origin.clone(),
    ..rpc_task_info(&task.info)
  }
}

pub(crate) fn rpc_why(explain: TaskExplain) -> RpcWhy {
  RpcWhy {
    id: explain.id,
    path: explain.name,
    state: task_state(
      explain.state,
      explain.reason,
      explain.wanted,
      explain.live,
    ),
    supported: explain.supported,
    vetoed: explain.vetoed,
    pinned: explain.pinned,
    saved_pin: explain.saved_pin,
    required_by: explain.required_by,
    deps: explain
      .deps
      .into_iter()
      .map(|d| RpcWhyDep {
        path: d.name,
        state: task_state(d.state, d.reason, d.wanted, d.live),
        satisfied: d.satisfied,
      })
      .collect(),
    attempts: explain.attempts,
  }
}

fn bad_target(err: impl ToString) -> RpcError {
  RpcError::new(codes::BAD_TARGET, err.to_string())
}

async fn list(
  pc: &TaskContext,
  target: &Target,
) -> Result<Vec<TaskInfo>, RpcError> {
  let selector = target.selector().map_err(bad_target)?;
  Ok(pc.list_tasks(selector).await)
}

/// The single match a one-task request needs.
fn one<T>(matches: Vec<T>, target: &Target) -> Result<T, RpcError> {
  let mut matches = matches.into_iter();
  match (matches.next(), matches.next()) {
    (Some(task), None) => Ok(task),
    (None, _) => Err(RpcError::new(
      codes::NO_MATCH,
      format!("no task matches '{}'", target),
    )),
    (Some(_), Some(_)) => Err(RpcError::new(
      codes::AMBIGUOUS,
      format!("'{}' matches more than one task", target),
    )),
  }
}

/// Exactly one task must match, and it must have a screen.
pub async fn resolve_screen(
  pc: &TaskContext,
  target: &Target,
) -> Result<(TaskInfo, ScreenHandle), RpcError> {
  let task = one(list(pc, target).await?, target)?;
  match task.vt.clone() {
    Some(vt) => Ok((task, vt)),
    None => Err(RpcError::new(
      codes::NO_SCREEN,
      format!("'{}' has no screen", task.name()),
    )),
  }
}

async fn handle_rpc(
  ctx: &ServerCtx,
  req: RpcRequest,
) -> Result<Value, RpcError> {
  let (pc, project) = (&ctx.pc, &ctx.project);
  let config = project.config();
  let config = config.as_ref();
  match req {
    RpcRequest::Attach { .. }
    | RpcRequest::Wait { .. }
    | RpcRequest::Watch { .. }
    | RpcRequest::Logs { follow: true, .. }
    | RpcRequest::Upgrade { .. } => {
      Err(RpcError::internal("handled by the connection loop"))
    }

    RpcRequest::Logs {
      targets,
      follow: false,
      lines,
      since_ms,
      after_seq,
    } => {
      let params = LogsParams {
        targets,
        lines,
        since_ms,
        after_seq,
      };
      logs(pc, params).await
    }

    RpcRequest::Command(command) => {
      let result = execute(pc, config, &command).await.map_err(|err| {
        let code = match &err {
          CommandError::InvalidTarget(_) => codes::BAD_TARGET,
          CommandError::InvalidCommand(_) => codes::INVALID_PARAMS,
          CommandError::Register(RegisterError::MissingDep(_)) => {
            codes::NO_MATCH
          }
          CommandError::Register(
            RegisterError::DepCycle(_) | RegisterError::Invalid(_),
          ) => codes::INVALID_PARAMS,
          CommandError::Move(MoveError::NotFound(_)) => codes::NO_MATCH,
          CommandError::Move(MoveError::Taken(_) | MoveError::UnderTask(_)) => {
            codes::PATH_TAKEN
          }
          CommandError::Move(
            MoveError::IntoItself
            | MoveError::BadAfter(_)
            | MoveError::DepCycle(_),
          ) => codes::INVALID_PARAMS,
          CommandError::Register(
            RegisterError::PathTaken(_)
            | RegisterError::PathNested(..)
            | RegisterError::FolderAt(_),
          ) => codes::PATH_TAKEN,
          CommandError::Register(
            RegisterError::BadDep(_)
            | RegisterError::ReservedSpace(_)
            | RegisterError::NoDefinition,
          ) => codes::BAD_TARGET,
          CommandError::Register(RegisterError::Changed) => codes::CHANGED,
          CommandError::Register(RegisterError::IdTaken)
          | CommandError::KernelClosed => codes::INTERNAL,
        };
        RpcError::new(code, err.to_string())
      })?;
      match result {
        CommandResult::Matched(matched) => {
          serde_json::to_value(ActResult { matched })
            .map_err(RpcError::internal)
        }
        CommandResult::None => Ok(ok_result()),
        CommandResult::Quitting(within) => serde_json::to_value(QuitResult {
          stop_within_ms: within.as_millis() as u64,
        })
        .map_err(RpcError::internal),
      }
    }

    RpcRequest::Ls { target } => {
      let target = target.unwrap_or_else(|| Target::glob("**"));
      let selector = target.selector().map_err(bad_target)?;
      let tasks = pc
        .describe(selector)
        .await
        .iter()
        .map(rpc_task_described)
        .collect();
      serde_json::to_value(TaskListResult { tasks }).map_err(RpcError::internal)
    }

    RpcRequest::Why { target } => {
      let selector = target.selector().map_err(bad_target)?;
      let explains = pc.explain(selector).await;
      let explain = one(explains, &target)?;
      serde_json::to_value(rpc_why(explain)).map_err(RpcError::internal)
    }

    RpcRequest::Reload {
      apply,
      plan: chosen,
    } => {
      let chosen = chosen
        .map(serde_json::from_value::<crate::reload::Plan>)
        .transpose()
        .map_err(|err| RpcError::new(codes::INVALID_PARAMS, err.to_string()))?;
      let mut plan = crate::reload::plan_reload(pc, project)
        .await
        .map_err(|err| RpcError::new(codes::BAD_CONFIG, format!("{err:#}")))?;
      if let Some(chosen) = &chosen {
        plan.take_choices(chosen);
      }
      let errors = if apply {
        let applied = crate::reload::apply(pc, project, &mut plan).await;
        applied
          .map_err(|err| RpcError::new(codes::BAD_CONFIG, format!("{err:#}")))?
      } else {
        Vec::new()
      };
      let result = crate::reload::ReloadResult {
        plan,
        applied: apply,
        errors,
      };
      serde_json::to_value(result).map_err(RpcError::internal)
    }

    RpcRequest::TasksDiff {} => {
      let _syncing = project.syncing().await;
      let live = crate::reload::Live::read(pc).await;
      let diff = crate::tasks_diff::tasks_diff(
        &project.base(),
        &config.defaults,
        &crate::task::config_tasks::project_dir(config),
        &live,
      );
      serde_json::to_value(diff).map_err(RpcError::internal)
    }

    RpcRequest::TasksSave { plan } => {
      let chosen = plan
        .map(serde_json::from_value::<crate::tasks_save::SavePlan>)
        .transpose()
        .map_err(|err| RpcError::new(codes::INVALID_PARAMS, err.to_string()))?;
      let result = crate::tasks_save::save(pc, project, chosen.as_ref())
        .await
        .map_err(|err| {
          let code = match err.is::<crate::config::config::InFile>() {
            true => codes::BAD_CONFIG,
            false => codes::UNSUPPORTED,
          };
          RpcError::new(code, format!("{err:#}"))
        })?;
      serde_json::to_value(result).map_err(RpcError::internal)
    }

    RpcRequest::Defaults {} => serde_json::to_value(DefaultsResult {
      defaults: added_defaults(config),
    })
    .map_err(RpcError::internal),

    RpcRequest::ViewSwitch { name, target } => {
      attach::view_switch(ctx, &name, &target).await
    }

    RpcRequest::ViewDetach { name } => attach::view_detach(ctx, &name).await,

    RpcRequest::Views {} => attach::views(ctx).await,

    RpcRequest::Screen { target } => {
      let (_, vt) = resolve_screen(pc, &target).await?;
      let screen = crate::term::ansi::render_frame_ansi(&vt.load());
      serde_json::to_value(ScreenResult { screen }).map_err(RpcError::internal)
    }
  }
}

#[cfg(test)]
mod tests {
  use std::{sync::Arc, time::Duration};

  use tokio::{io::duplex, time::timeout};

  use super::*;
  use crate::{
    command::Command,
    kernel::{
      kernel::Kernel,
      task::{TaskDef, TaskId},
      task_path::TaskPath,
    },
    protocol::{Request, client_handshake},
  };

  /// A task backing off says why, as an exited one does, and an idle one
  /// whose stop was given up on says so.
  #[test]
  fn backoff_carries_the_exit_on_the_wire() {
    use crate::kernel::task::ExitInfo;
    let state = |state, reason| {
      serde_json::to_value(task_state(state, reason, false, false)).unwrap()
    };
    assert_eq!(
      state(
        TaskState::Backoff(ExitInfo {
          ready_timeout: true,
          ..ExitInfo::code(0)
        }),
        Some(StateReason::ReadyTimeout)
      ),
      serde_json::json!({
        "state": "backoff", "exit_code": 0, "reason": "ready_timeout"
      })
    );
    assert_eq!(
      state(TaskState::Backoff(ExitInfo::signal(9)), None),
      serde_json::json!({"state": "backoff", "signal": 9})
    );
    assert_eq!(
      state(TaskState::Idle, Some(StateReason::KillTimeout)),
      serde_json::json!({"state": "idle", "reason": "kill_timeout"})
    );
  }

  #[tokio::test]
  async fn answers_concurrent_requests_by_id() {
    let config = Arc::new(Config::make_default());
    let kernel = Kernel::new();
    let pc = kernel.context();
    let kernel_handle = tokio::spawn(kernel.run());

    let ctx = ServerCtx::local(pc.clone(), config);
    let (mut sender, mut receiver, connection) = serve_duplex(&ctx, None);
    let hello = client_handshake(&mut sender, &mut receiver).await.unwrap();
    assert_eq!(hello.version, env!("CARGO_PKG_VERSION"));

    let requests = [
      (7, RpcRequest::Ls { target: None }),
      (
        8,
        RpcRequest::Why {
          target: Target::glob("nope"),
        },
      ),
      (9, RpcRequest::Ls { target: None }),
    ];
    for (id, request) in requests {
      let (method, params) = request.to_wire();
      sender
        .send_ctl(CtlMsg::Request(Request { id, method, params }))
        .await
        .unwrap();
    }
    let mut seen = Vec::new();
    for _ in 0..3 {
      match timeout(Duration::from_secs(2), receiver.recv_ctl())
        .await
        .unwrap()
        .unwrap()
      {
        CtlMsg::Response(response) => {
          match response.id {
            8 => assert_eq!(response.error.unwrap().code, codes::NO_MATCH),
            _ => assert!(response.error.is_none()),
          }
          seen.push(response.id);
        }
        msg => panic!("unexpected {msg:?}"),
      }
    }
    seen.sort();
    assert_eq!(seen, vec![7, 8, 9]);

    drop(sender);
    drop(receiver);
    timeout(Duration::from_secs(2), connection)
      .await
      .unwrap()
      .unwrap();
    pc.send(KernelCommand::Quit);
    timeout(Duration::from_secs(2), kernel_handle)
      .await
      .unwrap()
      .unwrap();
  }

  fn serve_duplex(
    ctx: &Arc<ServerCtx>,
    resumed: Option<Resumed>,
  ) -> (ConnSender, ConnReceiver, tokio::task::JoinHandle<()>) {
    let (client, server) = duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client);
    let (server_read, server_write) = tokio::io::split(server);
    let connection = tokio::spawn(dispatch_connection(
      ctx.clone(),
      Connections::register(ctx),
      ConnSender::new(server_write),
      ConnReceiver::new(server_read),
      // Stands in for a socket fd so the connection can be carried.
      Some(7),
      resumed,
    ));
    (
      ConnSender::new(client_write),
      ConnReceiver::new(client_read),
      connection,
    )
  }

  /// A watch starts with the tasks as `ls` has them, each with what it
  /// is listed after, then tells of each task added and removed among
  /// those its target selects.
  #[tokio::test]
  async fn a_watch_follows_what_its_target_selects() {
    let config = Arc::new(Config::make_default());
    let mut kernel = Kernel::new();
    let pc = kernel.context();
    for path in ["db", "web/ui"] {
      kernel.register_task(
        TaskDef {
          path: Some(TaskPath::new(path).unwrap()),
          ..Default::default()
        },
        |_| Box::new(crate::kernel::task::TargetTask),
      );
    }
    let kernel_handle = tokio::spawn(kernel.run());
    let ctx = ServerCtx::local(pc.clone(), config.clone());
    let watch = async |target: Option<Target>| {
      let (mut sender, mut receiver, _) = serve_duplex(&ctx, None);
      client_handshake(&mut sender, &mut receiver).await.unwrap();
      let (method, params) = RpcRequest::Watch { target }.to_wire();
      sender
        .send_ctl(CtlMsg::Request(Request {
          id: 1,
          method,
          params,
        }))
        .await
        .unwrap();
      (sender, receiver)
    };
    let (_all_tx, mut all) = watch(None).await;
    let (_web_tx, mut web) = watch(Some(Target::glob("web/**"))).await;

    let (name, params) = next_event(&mut all).await;
    assert_eq!(name, "tasks");
    let listed: Vec<(String, bool)> = params["tasks"]
      .as_array()
      .unwrap()
      .iter()
      .map(|t| {
        (
          t["path"].as_str().unwrap().to_string(),
          t["after"].is_null(),
        )
      })
      .collect();
    assert_eq!(
      listed,
      [("db".to_string(), true), ("web/ui".to_string(), false)]
    );
    let (name, params) = next_event(&mut web).await;
    assert_eq!(name, "tasks");
    assert_eq!(params["tasks"].as_array().unwrap().len(), 1);

    let add = |path: &str| Command::Add {
      target: Target::glob(path),
      spec: serde_yaml::from_str("{cmd: [sh, -c, 'true']}").unwrap(),
      place: Default::default(),
      start: false,
    };
    execute(&pc, &config, &add("api")).await.unwrap();
    execute(&pc, &config, &add("web/admin")).await.unwrap();
    let (name, params) = next_event(&mut all).await;
    assert_eq!(
      (name.as_str(), params["path"].as_str()),
      ("task", Some("api"))
    );
    assert_eq!(params["spec"]["cmd"][0], "sh");
    let (name, _) = next_event(&mut all).await;
    assert_eq!(name, "task");
    // What the target does not select is not told.
    let (name, params) = next_event(&mut web).await;
    assert_eq!(
      (name.as_str(), params["path"].as_str()),
      ("task", Some("web/admin"))
    );
    let id = params["id"].clone();

    let remove = Command::Remove {
      target: Target::glob("web/admin"),
    };
    execute(&pc, &config, &remove).await.unwrap();
    let (name, params) = next_event(&mut web).await;
    assert_eq!((name.as_str(), params["id"].clone()), ("task-removed", id));

    pc.send(KernelCommand::Quit);
    timeout(Duration::from_secs(2), kernel_handle)
      .await
      .unwrap()
      .unwrap();
  }

  /// A probe whose verdict is in at once reports it, never a timeout,
  /// though its deadline has passed by the time the verdict is read.
  #[tokio::test]
  async fn a_probe_reports_its_verdict_not_a_timeout() {
    let config = Arc::new(Config::make_default());
    let mut kernel = Kernel::new();
    let pc = kernel.context();
    kernel.register_task(
      TaskDef {
        path: Some(TaskPath::new("db").unwrap()),
        pinned: true,
        ..Default::default()
      },
      |_| Box::new(crate::kernel::task::TargetTask),
    );
    let kernel_handle = tokio::spawn(kernel.run());
    let ctx = ServerCtx::local(pc.clone(), config);
    for _ in 0..20 {
      let (mut sender, mut receiver, connection) = serve_duplex(&ctx, None);
      client_handshake(&mut sender, &mut receiver).await.unwrap();
      let (method, params) = RpcRequest::Wait {
        target: Some(Target::glob("db")),
        command: None,
        wait_for: None,
        timeout_ms: Some(0),
      }
      .to_wire();
      sender
        .send_ctl(CtlMsg::Request(Request {
          id: 1,
          method,
          params,
        }))
        .await
        .unwrap();
      let done = loop {
        match timeout(Duration::from_secs(2), receiver.recv_ctl())
          .await
          .unwrap()
          .unwrap()
        {
          CtlMsg::Event(event) if event.name == "wait-done" => {
            break event.params;
          }
          _ => (),
        }
      };
      assert_eq!(done["wait"], "met", "{done}");
      drop(sender);
      drop(receiver);
      timeout(Duration::from_secs(2), connection)
        .await
        .unwrap()
        .unwrap();
    }
    pc.send(KernelCommand::Quit);
    timeout(Duration::from_secs(2), kernel_handle)
      .await
      .unwrap()
      .unwrap();
  }

  /// The next event of a session: its name and params.
  async fn next_event(
    receiver: &mut ConnReceiver,
  ) -> (String, serde_json::Value) {
    loop {
      if let CtlMsg::Event(event) =
        timeout(Duration::from_secs(2), receiver.recv_ctl())
          .await
          .unwrap()
          .unwrap()
      {
        return (event.name, event.params);
      }
    }
  }

  /// A task removed while waited on is reported as such, as it last
  /// was; an exit wait on it is met.
  #[tokio::test]
  async fn a_removed_task_is_reported_whole() {
    let config = Arc::new(Config::make_default());
    let mut kernel = Kernel::new();
    let pc = kernel.context();
    let db = kernel.register_task(
      TaskDef {
        path: Some(TaskPath::new("db").unwrap()),
        pinned: true,
        ..Default::default()
      },
      |_| Box::new(crate::kernel::task::TargetTask),
    );
    let kernel_handle = tokio::spawn(kernel.run());
    let ctx = ServerCtx::local(pc.clone(), config);
    let (mut sender, mut receiver, connection) = serve_duplex(&ctx, None);
    client_handshake(&mut sender, &mut receiver).await.unwrap();
    let (method, params) = RpcRequest::Wait {
      target: Some(Target::glob("db")),
      command: None,
      wait_for: Some(crate::protocol::WaitFor::Exit),
      timeout_ms: None,
    }
    .to_wire();
    sender
      .send_ctl(CtlMsg::Request(Request {
        id: 1,
        method,
        params,
      }))
      .await
      .unwrap();
    let (name, set) = next_event(&mut receiver).await;
    assert_eq!(name, "tasks");
    assert_eq!(set["tasks"][0]["wait"], "pending", "{set}");

    pc.send(KernelCommand::Remove(TaskSelector::Id(db), None));
    let (name, task) = next_event(&mut receiver).await;
    assert_eq!(name, "task-removed");
    assert_eq!(task["path"], "db", "{task}");
    assert_eq!(task["wait"], "met", "{task}");
    assert_eq!(task["removed"], true, "{task}");
    let (name, done) = next_event(&mut receiver).await;
    assert_eq!(name, "wait-done");
    assert_eq!(done["wait"], "met", "{done}");
    assert_eq!(done["tasks"][0]["removed"], true, "{done}");

    drop(sender);
    drop(receiver);
    timeout(Duration::from_secs(2), connection)
      .await
      .unwrap()
      .unwrap();
    pc.send(KernelCommand::Quit);
    timeout(Duration::from_secs(2), kernel_handle)
      .await
      .unwrap()
      .unwrap();
  }

  /// A kernel with a target task at each of `paths`, served in-process.
  fn logs_fixture(
    paths: &[&str],
  ) -> (Arc<ServerCtx>, Vec<TaskId>, tokio::task::JoinHandle<()>) {
    let mut kernel = Kernel::new();
    let pc = kernel.context();
    let ids = paths
      .iter()
      .map(|path| {
        kernel.register_task(
          TaskDef {
            path: Some(TaskPath::new(*path).unwrap()),
            ..Default::default()
          },
          |_| Box::new(crate::kernel::task::TargetTask),
        )
      })
      .collect();
    let kernel_handle = tokio::spawn(kernel.run());
    let ctx = ServerCtx::local(pc, Arc::new(Config::make_default()));
    (ctx, ids, kernel_handle)
  }

  fn log(ctx: &ServerCtx, task: TaskId, texts: &[&str], open: Option<&str>) {
    use crate::kernel::logs::RecordKind;
    let lines = texts.iter().map(|t| RecordKind::Line(t.to_string()));
    ctx.pc.logs().push(task, lines, open.map(str::to_string));
  }

  async fn request(sender: &mut ConnSender, id: u64, request: RpcRequest) {
    let (method, params) = request.to_wire();
    let request = CtlMsg::Request(Request { id, method, params });
    sender.send_ctl(request).await.unwrap();
  }

  async fn response(
    receiver: &mut ConnReceiver,
  ) -> Result<serde_json::Value, RpcError> {
    match timeout(Duration::from_secs(2), receiver.recv_ctl())
      .await
      .unwrap()
      .unwrap()
    {
      CtlMsg::Response(response) => match response.error {
        Some(error) => Err(error),
        None => Ok(response.result.unwrap_or_default()),
      },
      msg => panic!("unexpected {msg:?}"),
    }
  }

  /// `(task, kind, text or count)` for each record.
  fn logged(result: &serde_json::Value) -> Vec<String> {
    let records = result["records"].as_array().unwrap();
    let detail = |r: &serde_json::Value| match r["kind"].as_str().unwrap() {
      "dropped" => r["count"].to_string(),
      _ => r["text"].as_str().unwrap_or_default().to_string(),
    };
    records
      .iter()
      .map(|r| {
        format!(
          "{} {} {}",
          r["task"].as_str().unwrap(),
          r["kind"].as_str().unwrap(),
          detail(r)
        )
      })
      .map(|line| line.trim_end().to_string())
      .collect()
  }

  async fn quit(ctx: &ServerCtx, kernel_handle: tokio::task::JoinHandle<()>) {
    ctx.pc.send(KernelCommand::Quit);
    timeout(Duration::from_secs(2), kernel_handle)
      .await
      .unwrap()
      .unwrap();
  }

  #[tokio::test]
  async fn logs_answers_with_the_last_records_then_the_open_lines() {
    let (ctx, ids, kernel_handle) = logs_fixture(&["web", "db", "other"]);
    log(&ctx, ids[0], &["w1", "w2"], None);
    log(&ctx, ids[1], &["d1"], Some("d-open"));
    log(&ctx, ids[2], &["o1"], None);
    log(&ctx, ids[0], &["w3"], Some("w-open"));

    let (mut sender, mut receiver, connection) = serve_duplex(&ctx, None);
    client_handshake(&mut sender, &mut receiver).await.unwrap();
    let logs = |targets: Vec<Target>, lines| RpcRequest::Logs {
      targets,
      follow: false,
      lines,
      since_ms: None,
      after_seq: None,
    };
    request(
      &mut sender,
      1,
      logs(vec![Target::glob("web"), Target::glob("db")], Some(2)),
    )
    .await;
    let result = response(&mut receiver).await.unwrap();
    assert_eq!(
      logged(&result),
      [
        "db line d1",
        "web line w3",
        "web open w-open",
        "db open d-open"
      ]
    );
    assert_eq!(result["records"][0]["seq"], 3, "{result}");
    assert!(result["records"][0]["time_ms"].is_u64(), "{result}");

    // Every task by default; `lines: 0` leaves out the open ones too.
    request(&mut sender, 2, logs(Vec::new(), None)).await;
    assert_eq!(logged(&response(&mut receiver).await.unwrap()).len(), 7);
    request(&mut sender, 3, logs(Vec::new(), Some(0))).await;
    assert!(logged(&response(&mut receiver).await.unwrap()).is_empty());

    request(&mut sender, 4, logs(vec![Target::glob("nope")], None)).await;
    let error = response(&mut receiver).await.unwrap_err();
    assert_eq!(error.code, codes::NO_MATCH);

    drop(sender);
    drop(receiver);
    timeout(Duration::from_secs(2), connection)
      .await
      .unwrap()
      .unwrap();
    quit(&ctx, kernel_handle).await;
  }

  #[tokio::test]
  async fn following_logs_sends_new_records_as_the_set_changes() {
    let (ctx, ids, kernel_handle) = logs_fixture(&["web/a", "db"]);
    log(&ctx, ids[0], &["before"], Some("open"));
    log(&ctx, ids[1], &["db-before"], None);

    let (mut sender, mut receiver, connection) = serve_duplex(&ctx, None);
    client_handshake(&mut sender, &mut receiver).await.unwrap();
    request(
      &mut sender,
      1,
      RpcRequest::Logs {
        targets: vec![Target::glob("web/*")],
        follow: true,
        lines: None,
        since_ms: None,
        after_seq: None,
      },
    )
    .await;
    // The backlog, without the open line: it's logged when it's done.
    let backlog = response(&mut receiver).await.unwrap();
    assert_eq!(logged(&backlog), ["web/a line before"]);

    log(&ctx, ids[1], &["db-after"], None);
    log(&ctx, ids[0], &["after"], None);
    let (name, batch) = next_event(&mut receiver).await;
    assert_eq!(name, "logs");
    assert_eq!(logged(&batch), ["web/a line after"]);

    // A task added where the glob looks joins the set.
    let b = ctx.pc.register(
      TaskDef {
        path: Some(TaskPath::new("web/b").unwrap()),
        ..Default::default()
      },
      Box::new(|_| Box::new(crate::kernel::task::TargetTask)),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let batch = loop {
      log(&ctx, b, &["b1"], None);
      let next = timeout(Duration::from_millis(20), receiver.recv_ctl()).await;
      if let Ok(Ok(CtlMsg::Event(event))) = next {
        break event.params;
      }
      assert!(std::time::Instant::now() < deadline, "web/b never joined");
    };
    assert_eq!(logged(&batch)[0], "web/b line b1");

    // More than a ring holds between two reads.
    let many: Vec<String> = (0..crate::kernel::logs::RING_LEN + 1)
      .map(|i| i.to_string())
      .collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    log(&ctx, ids[0], &many, None);
    let (_, batch) = next_event(&mut receiver).await;
    let batch = logged(&batch);
    assert_eq!(batch[0], "web/a dropped 1");
    assert_eq!(batch[1], "web/a line 1");
    assert_eq!(batch.len(), crate::kernel::logs::RING_LEN + 1);

    drop(sender);
    drop(receiver);
    timeout(Duration::from_secs(2), connection)
      .await
      .unwrap()
      .unwrap();
    quit(&ctx, kernel_handle).await;
  }

  /// Records past `MAX_FRAME` (16 MiB) paginate via `more` / `after_seq`
  /// for snapshot `logs` and split across `logs` events for `follow`.
  #[tokio::test]
  async fn large_logs_split_across_frames_for_snapshot_and_follow() {
    let (ctx, ids, kernel_handle) = logs_fixture(&["web"]);
    // 1,200 × 16 KiB ≈ 19.2 MiB (> MAX_FRAME = 16 MiB).
    let count = 1_200usize;
    let payload = "x".repeat(16 * 1024);
    let batch: Vec<&str> = vec![payload.as_str(); count];
    log(&ctx, ids[0], &batch, Some("tail-open"));

    let (mut sender, mut receiver, connection) = serve_duplex(&ctx, None);
    client_handshake(&mut sender, &mut receiver).await.unwrap();

    // Non-follow snapshot paginates through every record plus the open line.
    let mut after_seq = None;
    let mut id = 1u64;
    let mut pages = 0usize;
    let mut seen_lines = 0usize;
    let mut saw_open = false;
    loop {
      request(
        &mut sender,
        id,
        RpcRequest::Logs {
          targets: Vec::new(),
          follow: false,
          lines: None,
          since_ms: None,
          after_seq,
        },
      )
      .await;
      id += 1;
      let result: crate::protocol::rpc::LogsResult =
        serde_json::from_value(response(&mut receiver).await.unwrap()).unwrap();
      pages += 1;
      for record in &result.records {
        match &record.kind {
          crate::protocol::rpc::RpcLogKind::Line { text } => {
            assert_eq!(text.len(), payload.len());
            seen_lines += 1;
          }
          crate::protocol::rpc::RpcLogKind::Open { text } => {
            assert_eq!(text, "tail-open");
            assert!(!result.more, "open line must wait for the last page");
            saw_open = true;
          }
          other => panic!("unexpected record: {other:?}"),
        }
      }
      if !result.more {
        break;
      }
      after_seq = result.records.iter().rev().find_map(|r| r.seq);
      assert!(after_seq.is_some());
    }
    assert!(pages > 1, "expected multiple pages, got {pages}");
    assert_eq!(seen_lines, count);
    assert!(saw_open);

    // Follow streams the oversized backlog across the ok response + events.
    request(
      &mut sender,
      id,
      RpcRequest::Logs {
        targets: Vec::new(),
        follow: true,
        lines: None,
        since_ms: None,
        after_seq: None,
      },
    )
    .await;
    let first: crate::protocol::rpc::LogsResult =
      serde_json::from_value(response(&mut receiver).await.unwrap()).unwrap();
    assert!(!first.more);
    let mut got = first.records.len();
    assert!(got < count, "expected backlog to split across events");
    while got < count {
      let (name, ev) = next_event(&mut receiver).await;
      assert_eq!(name, "logs");
      let ev: crate::protocol::rpc::LogsResult =
        serde_json::from_value(ev).unwrap();
      got += ev.records.len();
    }
    assert_eq!(got, count);

    // Oversized live batch also splits cleanly across events.
    log(&ctx, ids[0], &batch, None);
    let mut live = 0usize;
    let mut live_events = 0usize;
    while live < count {
      let (name, ev) = next_event(&mut receiver).await;
      assert_eq!(name, "logs");
      let ev: crate::protocol::rpc::LogsResult =
        serde_json::from_value(ev).unwrap();
      live += ev.records.len();
      live_events += 1;
    }
    assert_eq!(live, count);
    assert!(
      live_events > 1,
      "expected live batch to split across events"
    );

    drop(sender);
    drop(receiver);
    timeout(Duration::from_secs(2), connection)
      .await
      .unwrap()
      .unwrap();
    quit(&ctx, kernel_handle).await;
  }

  /// A newly added task that starts and logs immediately does not lose
  /// its initial records in `logs -f`, even when another task logs
  /// concurrently.
  #[tokio::test]
  async fn following_logs_keeps_early_records_of_a_newly_added_task() {
    use crate::kernel::{
      logs::RecordKind,
      task::{Effects, ExitInfo, Task, TaskCmd},
    };

    struct BurstTask(crate::kernel::kernel_message::TaskContext);
    impl Task for BurstTask {
      fn handle_cmd(&mut self, cmd: TaskCmd, fx: &mut Effects) {
        if matches!(cmd, TaskCmd::Start(_)) {
          self.0.logs().push(
            self.0.task_id,
            [
              RecordKind::Started,
              RecordKind::Line("first-line".into()),
              RecordKind::Exited(ExitInfo::code(0)),
            ],
            None,
          );
          fx.started();
          fx.stopped(ExitInfo::code(0));
        }
      }
    }

    let (ctx, ids, kernel_handle) = logs_fixture(&["web/a"]);
    let (mut sender, mut receiver, connection) = serve_duplex(&ctx, None);
    client_handshake(&mut sender, &mut receiver).await.unwrap();
    request(
      &mut sender,
      1,
      RpcRequest::Logs {
        targets: vec![Target::glob("web/*")],
        follow: true,
        lines: None,
        since_ms: None,
        after_seq: None,
      },
    )
    .await;
    response(&mut receiver).await.unwrap();

    // Register and autostart `web/b` while also logging on `web/a`.
    let _b = ctx.pc.register(
      TaskDef {
        path: Some(TaskPath::new("web/b").unwrap()),
        pinned: true,
        ..Default::default()
      },
      Box::new(|tc| Box::new(BurstTask(tc))),
    );
    log(&ctx, ids[0], &["a-concurrent"], None);

    let mut seen = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !seen.iter().any(|line| line == "web/b exited") {
      let left = deadline.saturating_duration_since(std::time::Instant::now());
      assert!(!left.is_zero(), "missed web/b records; saw {seen:?}");
      let (name, ev) = timeout(left, next_event(&mut receiver)).await.unwrap();
      assert_eq!(name, "logs");
      seen.extend(logged(&ev));
    }
    let b_lines: Vec<&str> = seen
      .iter()
      .map(String::as_str)
      .filter(|line| line.starts_with("web/b "))
      .collect();
    assert_eq!(
      b_lines,
      ["web/b started", "web/b line first-line", "web/b exited"]
    );

    drop(sender);
    drop(receiver);
    timeout(Duration::from_secs(2), connection)
      .await
      .unwrap()
      .unwrap();
    quit(&ctx, kernel_handle).await;
  }

  /// The log store doesn't survive an upgrade: a following client is
  /// told so by the next image.
  #[tokio::test]
  async fn an_upgrade_ends_a_logs_session_with_a_bye() {
    let (ctx, _, kernel_handle) = logs_fixture(&["web"]);
    let (mut sender, mut receiver, connection) = serve_duplex(&ctx, None);
    client_handshake(&mut sender, &mut receiver).await.unwrap();
    request(
      &mut sender,
      1,
      RpcRequest::Logs {
        targets: Vec::new(),
        follow: true,
        lines: None,
        since_ms: None,
        after_seq: None,
      },
    )
    .await;
    response(&mut receiver).await.unwrap();

    let reply = ctx.connections.freeze_all().await.pop().unwrap();
    let frozen = timeout(Duration::from_secs(2), reply)
      .await
      .expect("froze in time")
      .unwrap()
      .expect("carried");
    assert!(matches!(frozen.kind, snap::ConnectionKind::Rpc { .. }));
    let owed = snap::from_base64(&frozen.buffered_output).unwrap();
    let owed = String::from_utf8_lossy(&owed);
    assert!(owed.contains(r#""code":"upgrade""#), "{owed}");
    connection.abort();
    quit(&ctx, kernel_handle).await;
  }

  #[tokio::test]
  async fn a_connection_freezes_before_its_hello_and_resumes() {
    let kernel = Kernel::new();
    let pc = kernel.context();
    let kernel_handle = tokio::spawn(kernel.run());
    let ctx = ServerCtx::local(pc.clone(), Arc::new(Config::make_default()));

    // Connected, but no hello yet: the freeze must not wait for one.
    let (_sender, _receiver, connection) = serve_duplex(&ctx, None);
    let reply = ctx.connections.freeze_all().await.pop().unwrap();
    let frozen = timeout(Duration::from_secs(2), reply)
      .await
      .expect("froze in time")
      .unwrap()
      .expect("carried");
    assert_eq!(frozen.hello, None);
    connection.abort();

    // The next image answers the hello when it comes.
    let resumed = Resumed {
      hello: None,
      pending_upgrade: None,
    };
    let (mut sender, mut receiver, _connection) =
      serve_duplex(&ctx, Some(resumed));
    client_handshake(&mut sender, &mut receiver).await.unwrap();

    pc.send(KernelCommand::Quit);
    timeout(Duration::from_secs(2), kernel_handle)
      .await
      .unwrap()
      .unwrap();
  }

  #[tokio::test]
  async fn another_protocol_gets_a_bye() {
    let kernel = Kernel::new();
    let pc = kernel.context();
    let kernel_handle = tokio::spawn(kernel.run());
    let ctx = ServerCtx::local(pc.clone(), Arc::new(Config::make_default()));

    let (mut sender, mut receiver, connection) = serve_duplex(&ctx, None);
    sender
      .send_ctl(CtlMsg::Hello(Hello {
        protocol: 999,
        version: "99.0.0".to_string(),
        app: "dekit future".to_string(),
        features: vec![],
      }))
      .await
      .unwrap();
    match receiver.recv_ctl().await.unwrap() {
      CtlMsg::Bye(bye) => assert_eq!(bye.code, codes::UNSUPPORTED_PROTOCOL),
      msg => panic!("expected bye, got {msg:?}"),
    }
    // The runner hangs up after the bye.
    timeout(Duration::from_secs(2), connection)
      .await
      .unwrap()
      .unwrap();

    pc.send(KernelCommand::Quit);
    timeout(Duration::from_secs(2), kernel_handle)
      .await
      .unwrap()
      .unwrap();
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn a_quitting_runner_takes_no_new_clients() {
    let dir =
      std::env::temp_dir().join(format!("dk-quit-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("s.sock");
    let socket = bind_server_socket(&path).await.unwrap();
    let kernel = Kernel::new();
    let pc = kernel.context();
    let ctx = Arc::new(ServerCtx {
      quitting: kernel.quitting(),
      ..Arc::into_inner(ServerCtx::local(
        pc.clone(),
        Arc::new(Config::make_default()),
      ))
      .unwrap()
    });
    let kernel_handle = tokio::spawn(kernel.run());
    let server =
      tokio::spawn(serve(ctx.clone(), socket, kernel_handle, Vec::new()));
    let path = path.to_str().unwrap();
    let (mut sender, mut receiver) =
      crate::runner::socket::connect_socket(path).await.unwrap();
    client_handshake(&mut sender, &mut receiver).await.unwrap();

    pc.send(KernelCommand::Quit);
    // Its end fails in tests, which have no process waiter to drop.
    let _ = timeout(Duration::from_secs(2), server).await.unwrap();
    // Refused: a client waits for the runner to go and starts the next,
    // where an accepted one would be dropped without a word.
    let connected = timeout(
      Duration::from_secs(2),
      crate::runner::socket::connect_socket(path),
    )
    .await
    .unwrap();
    assert!(connected.is_err());
    let _ = std::fs::remove_dir_all(&dir);
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn a_client_arriving_during_a_freeze_is_served_after_it() {
    let dir =
      std::env::temp_dir().join(format!("dk-accept-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("s.sock");
    let socket = bind_server_socket(&path).await.unwrap();
    let kernel = Kernel::new();
    let pc = kernel.context();
    let kernel_handle = tokio::spawn(kernel.run());
    let ctx = ServerCtx::local(pc.clone(), Arc::new(Config::make_default()));
    let server =
      tokio::spawn(serve(ctx.clone(), socket, kernel_handle, Vec::new()));
    let path = path.to_str().unwrap();

    // A first client proves the accept loop runs.
    let (mut sender, mut receiver) =
      crate::runner::socket::connect_socket(path).await.unwrap();
    client_handshake(&mut sender, &mut receiver).await.unwrap();

    let replies = ctx.connections.freeze_all().await;
    assert_eq!(replies.len(), 1);
    // Waits in the backlog while connections are frozen.
    let (mut late_sender, mut late_receiver) =
      crate::runner::socket::connect_socket(path).await.unwrap();
    ctx.connections.thaw_all();
    timeout(
      Duration::from_secs(2),
      client_handshake(&mut late_sender, &mut late_receiver),
    )
    .await
    .expect("served after the thaw")
    .unwrap();

    pc.send(KernelCommand::Quit);
    let _ = timeout(Duration::from_secs(2), server).await;
    let _ = std::fs::remove_dir_all(&dir);
  }

  /// A quit before the runner is up takes the old save's place, or leaves
  /// it: a save that fails loses neither.
  #[test]
  fn a_save_that_fails_keeps_the_old_one() {
    let dir = crate::test_util::TempDir::new("old-save");
    let path = dir.0.join("a.json");
    let aside = dir.0.join("a.json.old");
    let read = |path: &PathBuf| std::fs::read_to_string(path).ok();
    let snapshot = || KernelSnapshot {
      next_task_id: 1,
      tasks: Vec::new(),
      folders: Vec::new(),
    };
    let slot = |readable| {
      std::fs::write(&path, "old").unwrap();
      let path = path.clone();
      Arc::new(Mutex::new(Some(OldSave { path, readable })))
    };
    let writes = || -> SaveFn {
      let path = path.clone();
      Box::new(move |_| {
        std::fs::write(&path, "new").map_err(|err| err.to_string())
      })
    };

    let old = slot(true);
    let fails: SaveFn = Box::new(|_| Err("full".to_string()));
    assert!(save_over(old.clone(), fails)(snapshot()).is_err());
    assert_eq!(read(&path).as_deref(), Some("old"));
    // Coming up after a save leaves that alone.
    save_over(old.clone(), writes())(snapshot()).unwrap();
    clear_old_save(&old);
    assert_eq!(read(&path).as_deref(), Some("new"));

    let old = slot(false);
    save_over(old.clone(), writes())(snapshot()).unwrap();
    clear_old_save(&old);
    assert_eq!(read(&path).as_deref(), Some("new"));
    assert_eq!(read(&aside).as_deref(), Some("old"));

    // It can't be set aside: nothing is written over it.
    std::fs::remove_file(&aside).unwrap();
    std::fs::create_dir(&aside).unwrap();
    let old = slot(false);
    assert!(save_over(old, writes())(snapshot()).is_err());
    assert_eq!(read(&path).as_deref(), Some("old"));
  }
}
