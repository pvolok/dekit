use std::{
  collections::{HashMap, VecDeque},
  pin::Pin,
  sync::{Arc, Mutex},
  time::Duration,
};

use serde_json::Value;
use tokio::{
  sync::{
    mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
    oneshot,
  },
  time::Sleep,
};

use crate::{
  dekit::server::{
    ConnCtl, ServerCtx, SessionConn, carried, finish, resolve_screen,
    task_state,
  },
  kernel::{
    kernel_message::{
      KernelCommand, ScreenHandle, TaskContext, TaskSelector, WaitCond,
      WaitEvent, WaitOn, WaitTask,
    },
    task::TaskId,
  },
  protocol::{
    Bye, ConnReceiver, ConnSender, CtlMsg, Event, Feature, Msg, RpcError,
    RpcState, ScreenCommand, TermCaps, codes,
    ctl::{
      CopyEvent, EVENT_COPY, EVENT_NOTIFY, EVENT_SCREEN, EVENT_SCREEN_STATE,
      FEATURE_SCREEN_STATE, Hello, MouseReports, NotifyEvent, ScreenStateEvent,
      input_of, is_input_event,
    },
    ok_result,
    rpc::{RpcTaskRef, RpcView, ViewsResult},
    screen,
  },
  target::Target,
  task::{
    copy_mode::CopyMove,
    task_screen::{ObserverId, ScreenNotify, ScrollUnit, TaskScreenCmd},
  },
  term::{
    Frame, Geometry, MouseProtocolMode, Painter, Progress, TermEvent,
    key::{KeyCode, KeyEventKind, KeyMods},
    reveal,
    vt::emit,
  },
  upgrade::snapshot as snap,
};

/// What an attach request asked for, kept for the session's life: the
/// geometry follows the client's resizes, and all of it goes into the
/// snapshot when the session is carried across an upgrade.
pub struct Attachment {
  pub geometry: Geometry,
  /// End the session when the task's execution finishes.
  pub until_exit: bool,
  /// The client's terminal, as it said; `None` from a client that did
  /// not say, which is painted as a plain true-color terminal.
  pub caps: Option<TermCaps>,
  /// The view's name, if it is one, for `view_switch` and `view_detach`.
  pub name: Option<String>,
  /// Keep the session when the task it shows is removed.
  pub stay: bool,
}

impl Attachment {
  fn snapshot(&self, task: TaskId) -> snap::ConnectionKind {
    snap::ConnectionKind::Attach {
      task: task.0,
      width: self.geometry.size.width,
      height: self.geometry.size.height,
      until_exit: self.until_exit,
      caps: self.caps,
      cell_pixels: self.geometry.cell_pixels,
      name: self.name.clone(),
      stay: self.stay,
    }
  }
}

/// The views of a runner: its named attach sessions.
#[derive(Default)]
pub struct Views {
  inner: Mutex<HashMap<String, View>>,
}

struct View {
  ctl: UnboundedSender<ViewCtl>,
  /// What it shows: `None` once that task was removed (`stay`).
  task: Option<TaskId>,
}

/// Answered at once, frozen or not: a request on another connection
/// waits for the answer, and that connection's freeze waits for it.
enum ViewCtl {
  /// Show this task instead; `reply` once it does.
  Switch {
    task: TaskId,
    vt: ScreenHandle,
    reply: oneshot::Sender<Result<(), RpcError>>,
  },
  /// End the session as its own detach would.
  Detach {
    reply: oneshot::Sender<Result<(), RpcError>>,
  },
}

/// A view's name, held until its session ends.
pub struct ViewReg {
  ctx: Arc<ServerCtx>,
  name: String,
  ctl: UnboundedReceiver<ViewCtl>,
}

impl ViewReg {
  fn register(
    ctx: &Arc<ServerCtx>,
    name: &str,
    task: Option<TaskId>,
  ) -> Result<ViewReg, RpcError> {
    let valid = !name.is_empty()
      && name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !valid {
      let message = format!(
        "bad view name '{name}': use letters, digits, '.', '_' and '-'"
      );
      return Err(RpcError::new(codes::INVALID_PARAMS, message));
    }
    let mut views = ctx.views.inner.lock().expect("views lock");
    if views.contains_key(name) {
      let message = format!("a view named '{name}' is attached");
      return Err(RpcError::new(codes::NAME_TAKEN, message));
    }
    let (tx, ctl) = unbounded_channel();
    views.insert(name.to_string(), View { ctl: tx, task });
    Ok(ViewReg {
      ctx: ctx.clone(),
      name: name.to_string(),
      ctl,
    })
  }

  fn shows(&self, task: Option<TaskId>) {
    let mut views = self.ctx.views.inner.lock().expect("views lock");
    if let Some(view) = views.get_mut(&self.name) {
      view.task = task;
    }
  }
}

impl Drop for ViewReg {
  fn drop(&mut self) {
    if let Ok(mut views) = self.ctx.views.inner.lock() {
      views.remove(&self.name);
    }
  }
}

fn view_ctl(
  ctx: &ServerCtx,
  name: &str,
) -> Result<UnboundedSender<ViewCtl>, RpcError> {
  let views = ctx.views.inner.lock().expect("views lock");
  match views.get(name) {
    Some(view) => Ok(view.ctl.clone()),
    None => Err(no_view(name)),
  }
}

fn no_view(name: &str) -> RpcError {
  RpcError::new(codes::NO_MATCH, format!("no view named '{name}'"))
}

/// `view_switch`: the view `name` shows `target` from now on.
pub async fn view_switch(
  ctx: &ServerCtx,
  name: &str,
  target: &Target,
) -> Result<Value, RpcError> {
  let ctl = view_ctl(ctx, name)?;
  let (task, vt) = resolve_screen(&ctx.pc, target).await?;
  let (reply, answer) = oneshot::channel();
  let switch = ViewCtl::Switch {
    task: task.id,
    vt,
    reply,
  };
  ask(&ctl, switch, answer, name).await
}

/// `view_detach`: ends the view `name`.
pub async fn view_detach(
  ctx: &ServerCtx,
  name: &str,
) -> Result<Value, RpcError> {
  let ctl = view_ctl(ctx, name)?;
  let (reply, answer) = oneshot::channel();
  ask(&ctl, ViewCtl::Detach { reply }, answer, name).await
}

async fn ask(
  ctl: &UnboundedSender<ViewCtl>,
  msg: ViewCtl,
  answer: oneshot::Receiver<Result<(), RpcError>>,
  name: &str,
) -> Result<Value, RpcError> {
  if ctl.send(msg).is_err() {
    return Err(no_view(name));
  }
  match answer.await {
    Ok(answer) => answer.map(|()| ok_result()),
    // The session ended first.
    Err(_) => Err(no_view(name)),
  }
}

/// Takes back the name of a session carried across an upgrade, before
/// any connection is served, so no request finds it missing.
pub fn reclaim(
  ctx: &Arc<ServerCtx>,
  attach: &Attachment,
  task: TaskId,
) -> Option<ViewReg> {
  let name = attach.name.as_deref()?;
  match ViewReg::register(ctx, name, Some(task)) {
    Ok(view) => Some(view),
    Err(err) => {
      log::warn!("Resumed attach session lost its name: {}", err.message);
      None
    }
  }
}

/// `views`: the views by name, with the task each shows.
pub async fn views(ctx: &ServerCtx) -> Result<Value, RpcError> {
  let mut named: Vec<(String, Option<TaskId>)> = {
    let views = ctx.views.inner.lock().expect("views lock");
    views
      .iter()
      .map(|(name, view)| (name.clone(), view.task))
      .collect()
  };
  named.sort();
  let mut views = Vec::new();
  for (name, task) in named {
    let task = match task {
      Some(id) => {
        ctx
          .pc
          .list_tasks(TaskSelector::Id(id))
          .await
          .first()
          .map(|info| RpcTaskRef {
            id,
            path: info.name(),
          })
      }
      None => None,
    };
    views.push(RpcView { name, task });
  }
  serde_json::to_value(ViewsResult { views }).map_err(RpcError::internal)
}

pub async fn attach_session(
  ctx: &Arc<ServerCtx>,
  mut conn: SessionConn,
  request_id: u64,
  target: Target,
  attach: Attachment,
) {
  let pc = &ctx.pc;
  let found = async {
    if attach.until_exit && (attach.name.is_some() || attach.stay) {
      let message = "`name` and `stay` don't go with `until_exit`";
      return Err(RpcError::new(codes::INVALID_PARAMS, message));
    }
    let (task, vt) = resolve_screen(pc, &target).await?;
    let view = match &attach.name {
      Some(name) => Some(ViewReg::register(ctx, name, Some(task.id))?),
      None => None,
    };
    Ok::<_, RpcError>((task, vt, view))
  };
  let (task, vt, view) = match found.await {
    Ok(found) => found,
    Err(error) => {
      if conn
        .sender
        .queue_ctl(CtlMsg::err(request_id, error))
        .is_ok()
      {
        finish(
          &mut conn.sender,
          &mut conn.reg.ctl,
          conn.fd,
          Some(&conn.hello),
          conn.receiver.buffered(),
        )
        .await;
      }
      return;
    }
  };
  if conn
    .sender
    .queue_ctl(CtlMsg::ok(request_id, ok_result()))
    .is_err()
  {
    return;
  }
  run_attached(ctx, conn, task.id, Some(vt), attach, view, false).await;
}

/// An attach session inherited across an upgrade: the task is re-observed
/// and the client gets a full repaint, swept in over what the old image
/// left on its terminal once the screen has settled. One that outlives
/// its task goes on without it if the task did not survive.
pub async fn resume_session(
  ctx: Arc<ServerCtx>,
  mut conn: SessionConn,
  task: TaskId,
  attach: Attachment,
  view: Option<ViewReg>,
) {
  let vt = match resolve_screen(&ctx.pc, &Target::Id(task)).await {
    Ok((_, vt)) => Some(vt),
    Err(_) if attach.stay => None,
    Err(_) => {
      let bye =
        CtlMsg::Bye(Bye::new(codes::QUIT, "task did not survive the upgrade"));
      if conn.sender.queue_ctl(bye).is_ok() {
        finish(
          &mut conn.sender,
          &mut conn.reg.ctl,
          conn.fd,
          Some(&conn.hello),
          conn.receiver.buffered(),
        )
        .await;
      }
      return;
    }
  };
  if vt.is_none()
    && let Some(view) = view.as_ref()
  {
    view.shows(None);
  }
  run_attached(&ctx, conn, task, vt, attach, view, true).await;
}

/// The task a session shows, observed.
struct Shown {
  task: TaskId,
  observer: ObserverId,
  vt: ScreenHandle,
  notifies: UnboundedReceiver<ScreenNotify>,
}

impl Shown {
  fn observe(
    pc: &TaskContext,
    task: TaskId,
    vt: ScreenHandle,
    geometry: Geometry,
  ) -> Shown {
    let observer = ObserverId::new();
    let (sink, notifies) = unbounded_channel();
    pc.send_msg(
      task,
      TaskScreenCmd::Attach {
        observer,
        geometry,
        sink,
      },
    );
    Shown {
      task,
      observer,
      vt,
      notifies,
    }
  }

  /// Stops observing: the screen must not keep our geometry. The
  /// `Detached` it answers with is never read.
  fn leave(self, pc: &TaskContext) {
    pc.send_msg(
      self.task,
      TaskScreenCmd::Detach {
        observer: self.observer,
      },
    );
  }
}

async fn run_attached(
  ctx: &Arc<ServerCtx>,
  conn: SessionConn,
  task: TaskId,
  vt: Option<ScreenHandle>,
  attach: Attachment,
  mut view: Option<ViewReg>,
  resumed: bool,
) {
  let SessionConn {
    mut reg,
    fd,
    hello,
    mut sender,
    mut receiver,
  } = conn;
  let hello = &hello;
  let pc = &ctx.pc;
  let caps = attach.caps.unwrap_or_default();
  if resumed {
    // The client's terminal still has whatever state the old image's
    // painting left.
    let mut reset = Vec::new();
    Painter::reset(&mut reset, &caps);
    if vt.is_none() {
      removed_notice(&mut reset, &attach.geometry);
    }
    if sender.queue_out(reset.into()).is_err() {
      return;
    }
  }
  let mut shown = vt.map(|vt| Shown::observe(pc, task, vt, attach.geometry));
  // Ends once the task has no process and won't start by itself, so a
  // task still waiting on its deps is not taken for one that has
  // finished.
  let until = attach
    .until_exit
    .then(|| pc.wait(WaitOn::Ids(vec![task]), WaitCond::Exit));
  let states = hello.has(FEATURE_SCREEN_STATE);
  let mut freeze = FreezeInfo {
    fd,
    hello,
    attach,
    task,
  };
  let mut painter = Painter::new(caps);
  let mut meta = AttachMeta::default();
  let end = session(
    pc,
    &mut shown,
    until,
    resumed,
    &mut sender,
    &mut receiver,
    &mut reg.ctl,
    view.as_mut(),
    &mut freeze,
    &mut painter,
    &mut meta,
    states,
  )
  .await;
  drop(view);
  let vt = shown.as_ref().map(|shown| shown.vt.clone());
  if let Some(shown) = shown {
    shown.leave(pc);
  }
  // Images and progress placed on the client's terminal go with the session.
  let mut cleanup = Vec::new();
  painter.cleanup(&mut cleanup);
  if meta.progress_emitted && meta.progress.is_some() {
    emit::osc_progress(&mut cleanup, None);
  }
  if !cleanup.is_empty() {
    let _ = sender.queue_out(cleanup.into());
  }
  let bye = match end {
    SessionEnd::TaskExited(state) => {
      // The final screen, before the task is reaped.
      let screen = vt.as_ref().and_then(final_screen_text);
      // A foreground `run` (the only `until_exit` caller) owns its
      // task; the runner reaps it here so a client that dies before
      // it could ask can never leak the task.
      pc.send(KernelCommand::Remove(TaskSelector::Id(freeze.task), None));
      Bye {
        state,
        screen,
        ..Bye::new(codes::TASK_EXITED, "")
      }
    }
    SessionEnd::Detached => Bye::new(codes::QUIT, ""),
    SessionEnd::Released => {
      Bye::new(codes::QUIT, "detached by `dekit view detach`")
    }
    // Said, so the client does not leave as if it had detached.
    SessionEnd::Closed => match *ctx.quitting.borrow() {
      true => Bye::new(codes::QUIT, "the runner stopped"),
      false => Bye::new(codes::QUIT, "the screen closed"),
    },
  };
  if sender.queue_ctl(CtlMsg::Bye(bye)).is_ok() {
    finish(
      &mut sender,
      &mut reg.ctl,
      fd,
      Some(hello),
      receiver.buffered(),
    )
    .await;
  }
}

/// How long a resumed session waits for the screen to stop changing
/// before sweeping it in, and the most it waits in all.
const REVEAL_SETTLE: Duration = Duration::from_millis(80);
const REVEAL_SETTLE_MAX: Duration = Duration::from_millis(300);

/// The sweep of a resumed session's first paint (`term::reveal`).
enum Reveal {
  Off,
  /// Waiting for the screen to settle; `deadline` caps the wait.
  Settling {
    deadline: tokio::time::Instant,
  },
  /// Frames still to write, one per `FRAME_INTERVAL`, painting `shown`.
  Sweeping {
    frames: VecDeque<Vec<u8>>,
    shown: Arc<Frame>,
  },
}

/// What the session reports when frozen for an upgrade.
struct FreezeInfo<'a> {
  fd: Option<i32>,
  hello: &'a Hello,
  attach: Attachment,
  /// The task shown, or the last one shown once it was removed.
  task: TaskId,
}

/// The task's final screen as ANSI text, trailing blank space trimmed,
/// or `None` if it is empty.
fn final_screen_text(vt: &ScreenHandle) -> Option<String> {
  let text = crate::term::ansi::render_frame_ansi(&vt.load());
  let trimmed = text.trim_end_matches(['\n', '\r', ' ']);
  if trimmed.is_empty() {
    None
  } else {
    Some(trimmed.to_string())
  }
}

/// The bottom line of a session whose task was removed (`stay`), over
/// the last screen it showed.
fn removed_notice(out: &mut Vec<u8>, geometry: &Geometry) {
  let size = geometry.size;
  if size.width == 0 || size.height == 0 {
    return;
  }
  let width = usize::from(size.width);
  let text = " The task was removed; q detaches. ";
  let line: String = text
    .chars()
    .chain(std::iter::repeat(' '))
    .take(width)
    .collect();
  out.extend_from_slice(
    format!("\x1b[{};1H\x1b[0;7m{line}\x1b[0m", size.height).as_bytes(),
  );
  emit::dec_reset(out, emit::DecMode::ShowCursor);
}

/// Before the first paint of a screen switched to: one smaller than the
/// client's terminal, which happens while a smaller client shows it too,
/// leaves the rest of the old screen showing, so it is cleared first, in
/// the paint's synchronized update.
fn uncover(
  painter: &mut Painter,
  vt: &ScreenHandle,
  present: &Option<ScreenHandle>,
  geometry: Geometry,
  out: &mut Vec<u8>,
) {
  let size = present.as_ref().unwrap_or(vt).load().size;
  if size.width >= geometry.size.width && size.height >= geometry.size.height {
    return;
  }
  if painter.caps().has(Feature::Sync) {
    emit::dec_set(out, emit::DecMode::SyncOutput);
  }
  // Cleared with the default background, into the state `assume` takes.
  out.extend_from_slice(emit::SGR_RESET.as_bytes());
  emit::dec_reset(out, emit::DecMode::ShowCursor);
  out.extend_from_slice(emit::CLEAR_ALL.as_bytes());
  painter.assume(None);
}

/// A key that leaves a session whose task was removed.
fn leaves(event: &TermEvent) -> bool {
  let TermEvent::Key(key) = event else {
    return false;
  };
  key.kind == KeyEventKind::Press
    && match (key.code, key.mods) {
      (KeyCode::Char('q'), mods) => mods.is_empty(),
      (KeyCode::Char('c'), mods) => mods == KeyMods::CONTROL,
      _ => false,
    }
}

/// The exit wait's verdict, when it is already in: the set as it ended.
fn verdict_in(
  until: &mut UnboundedReceiver<WaitEvent>,
) -> Option<Vec<WaitTask>> {
  while let Ok(event) = until.try_recv() {
    if let WaitEvent::Done { tasks, .. } = event {
      return Some(tasks);
    }
  }
  None
}

/// The task's final state, as its exit wait saw it end.
fn exit_state(tasks: &[WaitTask]) -> Option<RpcState> {
  tasks.first().map(|task| {
    let info = &task.info;
    task_state(info.state, info.reason, info.wanted, info.live)
  })
}

enum SessionEnd {
  /// The client detached: the console's `detach`.
  Detached,
  /// `view_detach`, from another connection.
  Released,
  /// Anything else: the client went away, or the screen or the runner
  /// did.
  Closed,
  /// `until_exit`: the attached task's execution finished, with the
  /// state its wait for the exit saw it end in.
  TaskExited(Option<RpcState>),
}

/// Screen metadata last emitted to the attached client, so changes are
/// forwarded once and active progress is cleared on detach/exit.
#[derive(Default)]
struct AttachMeta {
  title: String,
  cwd: Option<String>,
  progress: Option<Progress>,
  progress_emitted: bool,
}

#[allow(clippy::too_many_arguments)]
async fn session(
  pc: &TaskContext,
  shown: &mut Option<Shown>,
  mut until: Option<UnboundedReceiver<WaitEvent>>,
  resumed: bool,
  sender: &mut ConnSender,
  receiver: &mut ConnReceiver,
  ctl: &mut UnboundedReceiver<ConnCtl>,
  mut view: Option<&mut ViewReg>,
  freeze: &mut FreezeInfo<'_>,
  painter: &mut Painter,
  meta: &mut AttachMeta,
  states: bool,
) -> SessionEnd {
  // What the client was last told of the screen, with `screen-state`.
  let mut told: Option<ScreenStateEvent> = None;
  let mut state = |out: &mut Vec<u8>,
                   vt: &ScreenHandle,
                   present: &Option<ScreenHandle>,
                   sender: &mut ConnSender|
   -> bool {
    if !states {
      return true;
    }
    let now = screen_state(vt, present);
    if told.as_ref() == Some(&now) {
      return true;
    }
    // Ahead of the paint that shows it: what is queued goes first.
    if !out.is_empty() && sender.queue_out(std::mem::take(out).into()).is_err()
    {
      return false;
    }
    let event = CtlMsg::Event(Event {
      name: EVENT_SCREEN_STATE.to_string(),
      params: serde_json::to_value(&now).expect("a state serializes"),
    });
    told = Some(now);
    sender.queue_ctl(event).is_ok()
  };
  // Copy-mode surface, painted instead of the screen while set.
  let mut present: Option<ScreenHandle> = None;
  // Switched to another screen and not painted it yet: what the client
  // shows outside it is the old screen's.
  let mut switched = false;
  let mut batch = Vec::new();
  // Frozen for an upgrade: nothing read or painted until thawed.
  let mut frozen = false;
  // `until_exit`: the task's execution has finished, and how it ended.
  let mut ended = false;
  let mut final_state = None;
  // After an upgrade the client still shows the old kernel's paint, and
  // the first paint of the new one is swept in over it. Paints are held
  // until the screen has been quiet for a moment (the console redraws on
  // re-attach), at most `REVEAL_SETTLE_MAX`, so the sweep reveals the
  // task's settled screen. The sweep is paced by the loop, never awaited
  // inline: a client that stops reading stalls it, not its own input.
  let mut reveal = if resumed && shown.is_some() {
    Reveal::Settling {
      deadline: tokio::time::Instant::now() + REVEAL_SETTLE_MAX,
    }
  } else {
    Reveal::Off
  };
  let mut reveal_timer: Pin<Box<Sleep>> =
    Box::pin(tokio::time::sleep(REVEAL_SETTLE));
  loop {
    if ended && !frozen {
      // The task reports its exit only after its output reached the
      // vt, so painting now shows the complete final screen even if
      // render notifies are still queued.
      let mut out = Vec::new();
      if let Some(shown) = shown.as_ref() {
        if !state(&mut out, &shown.vt, &present, sender) {
          return SessionEnd::Closed;
        }
        render(painter, &shown.vt, &present, meta, &mut out);
      }
      if !out.is_empty() {
        let _ = sender.queue_out(out.into());
      }
      return SessionEnd::TaskExited(final_state.take());
    }
    let exit_watch = async {
      match until.as_mut() {
        Some(watch) => watch.recv().await,
        None => std::future::pending().await,
      }
    };
    let view_ctl = async {
      match view.as_mut() {
        Some(view) => view.ctl.recv().await,
        None => std::future::pending().await,
      }
    };
    let notified = async {
      match shown.as_mut() {
        Some(shown) => shown.notifies.recv_many(&mut batch, 256).await,
        None => std::future::pending().await,
      }
    };
    tokio::select! {
      msg = ctl.recv() => match msg {
        Some(ConnCtl::Freeze(reply)) => {
          frozen = true;
          let kind = freeze.attach.snapshot(freeze.task);
          let _ = reply.send(carried(
            freeze.fd,
            Some(freeze.hello),
            receiver.buffered(),
            sender,
            kind,
          ));
        }
        Some(ConnCtl::Thaw) => frozen = false,
        // The runner is exiting, which no freeze outlasts. A verdict the
        // kernel sent last still counts: the run has ended, not the
        // session.
        Some(ConnCtl::Close) | None => {
          match until.as_mut().and_then(verdict_in) {
            Some(tasks) => {
              frozen = false;
              ended = true;
              final_state = exit_state(&tasks);
            }
            None => return SessionEnd::Closed,
          }
        }
      },
      msg = view_ctl => match msg {
        Some(
          ViewCtl::Switch { reply, .. } | ViewCtl::Detach { reply },
        ) if frozen => {
          let message = "the runner is being upgraded; try again";
          let _ = reply.send(Err(RpcError::new(codes::BUSY, message)));
        }
        Some(ViewCtl::Switch { task, vt, reply }) => {
          if shown.as_ref().is_none_or(|shown| shown.task != task) {
            let next = Shown::observe(pc, task, vt, freeze.attach.geometry);
            if let Some(left) = shown.replace(next) {
              left.leave(pc);
            }
            freeze.task = task;
            present = None;
            switched = true;
            // The first paint of the new screen goes over what the
            // client shows: a diff from the old screen, or all of it
            // after the removed notice or a sweep cut short.
            if !matches!(reveal, Reveal::Off) {
              reveal = Reveal::Off;
              painter.assume(None);
            }
            if let Some(view) = view.as_ref() {
              view.shows(Some(task));
            }
          }
          let _ = reply.send(Ok(()));
        }
        Some(ViewCtl::Detach { reply }) => {
          let _ = reply.send(Ok(()));
          return SessionEnd::Released;
        }
        None => return SessionEnd::Closed,
      },
      // Painted only once the last paint is written: a client that stops
      // reading gets one catch-up paint when it reads again.
      n = notified, if !frozen && sender.pending().is_empty() => {
        if n == 0 {
          // The screen is gone: its task was removed.
          if !freeze.attach.stay {
            return SessionEnd::Closed;
          }
          *shown = None;
          present = None;
          reveal = Reveal::Off;
          batch.clear();
          let mut out = Vec::new();
          removed_notice(&mut out, &freeze.attach.geometry);
          painter.assume(None);
          if let Some(view) = view.as_ref() {
            view.shows(None);
          }
          if sender.queue_out(out.into()).is_err() {
            return SessionEnd::Closed;
          }
          continue;
        }
        let Some(vt) = shown.as_ref().map(|shown| shown.vt.clone()) else {
          continue;
        };
        let mut paint = false;
        let mut out = Vec::new();
        for notify in batch.drain(..) {
          match notify {
            ScreenNotify::Attached | ScreenNotify::Render => {
              paint = true
            }
            ScreenNotify::Bell => out.push(0x07),
            ScreenNotify::Notify {
              title,
              body,
              urgency,
            } => {
              let event = CtlMsg::Event(Event {
                name: EVENT_NOTIFY.to_string(),
                params: serde_json::to_value(NotifyEvent {
                  title,
                  body,
                  urgency: urgency.into(),
                })
                .expect("a notification serializes"),
              });
              if sender.queue_ctl(event).is_err() {
                return SessionEnd::Closed;
              }
            }
            ScreenNotify::Attention(value) => {
              emit::osc_request_attention(&mut out, &value);
            }
            ScreenNotify::CopyPresent { handle, .. } => {
              present = handle;
              paint = true;
            }
            // The client owns the user's clipboard: it knows which
            // terminal and machine the user is at, the runner does not.
            ScreenNotify::Yank { text } => {
              let event = CtlMsg::Event(Event {
                name: EVENT_COPY.to_string(),
                params: serde_json::to_value(CopyEvent { text })
                  .expect("a string serializes"),
              });
              if sender.queue_ctl(event).is_err() {
                return SessionEnd::Closed;
              }
            }
            ScreenNotify::Detached => return SessionEnd::Detached,
          }
        }
        if paint && !state(&mut out, &vt, &present, sender) {
          return SessionEnd::Closed;
        }
        match &reveal {
          Reveal::Off if paint => {
            if std::mem::take(&mut switched) {
              uncover(painter, &vt, &present, freeze.attach.geometry, &mut out);
            }
            render(painter, &vt, &present, meta, &mut out);
          }
          Reveal::Settling { deadline, .. } if paint => {
            let quiet = tokio::time::Instant::now() + REVEAL_SETTLE;
            reveal_timer.as_mut().reset(quiet.min(*deadline));
          }
          // The paint after the sweep catches up on anything drawn
          // meanwhile.
          Reveal::Off | Reveal::Settling { .. } | Reveal::Sweeping { .. } => (),
        }
        if !out.is_empty() && sender.queue_out(out.into()).is_err() {
          return SessionEnd::Closed;
        }
      }
      _ = reveal_timer.as_mut(), if !matches!(reveal, Reveal::Off) && !frozen && sender.pending().is_empty() => {
        let Some(vt) = shown.as_ref().map(|shown| shown.vt.clone()) else {
          reveal = Reveal::Off;
          continue;
        };
        let (mut frames, swept_frame) = match std::mem::replace(&mut reveal, Reveal::Off) {
          Reveal::Off => unreachable!("guarded"),
          Reveal::Settling { .. } => {
            let frame = present.as_ref().unwrap_or(&vt).load();
            let links = painter.caps().has(Feature::Hyperlinks);
            (VecDeque::from(reveal::frames(&frame, links)), frame)
          }
          Reveal::Sweeping { frames, shown } => (frames, shown),
        };
        let mut out = Vec::new();
        let swept = match frames.pop_front() {
          Some(frame) => {
            out = frame;
            true
          }
          None => false,
        };
        if frames.is_empty() {
          // The sweep painted `shown` whole with the cursor hidden; this
          // paint places the cursor and brings in what changed since.
          if swept {
            painter.assume(Some(swept_frame));
          }
          if !state(&mut out, &vt, &present, sender) {
            return SessionEnd::Closed;
          }
          render(painter, &vt, &present, meta, &mut out);
        } else {
          reveal = Reveal::Sweeping { frames, shown: swept_frame };
          reveal_timer
            .as_mut()
            .reset(tokio::time::Instant::now() + reveal::FRAME_INTERVAL);
        }
        if !out.is_empty() && sender.queue_out(out.into()).is_err() {
          return SessionEnd::Closed;
        }
      }
      written = sender.flush(), if !frozen && !sender.pending().is_empty() => {
        if written.is_err() {
          return SessionEnd::Closed;
        }
      }
      next = exit_watch, if !frozen => match next {
        Some(WaitEvent::Done { tasks, .. }) => {
          ended = true;
          final_state = exit_state(&tasks);
        }
        Some(WaitEvent::Set { .. } | WaitEvent::Changed(_)) => {}
        // The wait ends without a verdict only when the kernel is
        // shutting down: a session close, not a task exit.
        None => return SessionEnd::Closed,
      },
      msg = receiver.recv(), if !frozen => match msg {
        Some(Ok(Msg::Ctl(CtlMsg::Event(event)))) if is_input_event(&event.name) => {
          match input_of(event) {
            Ok(event) => {
              if let TermEvent::Resize(geometry) = &event {
                freeze.attach.geometry = *geometry;
                // The frames were cut for the old size; the paint the
                // resize brings repaints everything instead.
                if matches!(reveal, Reveal::Sweeping { .. }) {
                  reveal = Reveal::Off;
                  painter.assume(None);
                }
              }
              match shown.as_ref() {
                Some(shown) => pc.send_msg(
                  shown.task,
                  TaskScreenCmd::Input { observer: shown.observer, event },
                ),
                None if leaves(&event) => return SessionEnd::Detached,
                None => {
                  if let TermEvent::Resize(geometry) = &event {
                    let mut out = Vec::new();
                    removed_notice(&mut out, geometry);
                    if sender.queue_out(out.into()).is_err() {
                      return SessionEnd::Closed;
                    }
                  }
                }
              }
            }
            Err(err) => log::debug!("attach: dropping input event: {err}"),
          }
        }
        Some(Ok(Msg::Ctl(CtlMsg::Event(event)))) if event.name == EVENT_SCREEN => {
          match serde_json::from_value::<ScreenCommand>(event.params) {
            Ok(command) => {
              if let Some(shown) = shown.as_ref() {
                pc.send_msg(shown.task, screen_cmd(command));
              }
            }
            Err(err) => log::debug!("attach: dropping screen event: {err}"),
          }
        }
        Some(Ok(msg)) => log::debug!("attach: ignoring {msg:?}"),
        Some(Err(err)) => {
          log::debug!("attach: closing: {err}");
          return SessionEnd::Closed;
        }
        None => return SessionEnd::Closed,
      },
    }
  }
}

/// What a client that runs the stream through its own emulator needs to
/// know of the screen besides.
fn screen_state(
  vt: &ScreenHandle,
  present: &Option<ScreenHandle>,
) -> ScreenStateEvent {
  let live = vt.load();
  let shown = present.as_ref().map_or_else(|| live.clone(), |p| p.load());
  ScreenStateEvent {
    width: shown.size.width,
    height: shown.size.height,
    copy: present.is_some(),
    mouse: match live.mouse {
      MouseProtocolMode::None => None,
      MouseProtocolMode::Press => Some(MouseReports::Press),
      MouseProtocolMode::PressRelease => Some(MouseReports::PressRelease),
      MouseProtocolMode::ButtonMotion => Some(MouseReports::ButtonMotion),
      MouseProtocolMode::AnyMotion => Some(MouseReports::AnyMotion),
    },
  }
}

fn render(
  painter: &mut Painter,
  vt: &ScreenHandle,
  present: &Option<ScreenHandle>,
  meta: &mut AttachMeta,
  out: &mut Vec<u8>,
) {
  let live = vt.load();
  if live.title.as_ref() != meta.title.as_str() {
    meta.title = live.title.to_string();
    emit::osc_title(out, &meta.title);
  }
  if live.cwd.as_deref() != meta.cwd.as_deref() {
    meta.cwd = live.cwd.as_deref().map(str::to_string);
    if let Some(cwd) = meta.cwd.as_deref() {
      emit::osc_cwd(out, cwd);
    }
  }
  if live.progress != meta.progress {
    meta.progress = live.progress;
    if meta.progress.is_some() {
      meta.progress_emitted = true;
    }
    if meta.progress_emitted {
      emit::osc_progress(out, meta.progress);
    }
  }
  let frame = match present {
    Some(present) => present.load(),
    None => live,
  };
  painter.paint(out, &frame);
}

fn screen_cmd(command: ScreenCommand) -> TaskScreenCmd {
  match command {
    ScreenCommand::Scroll { delta, unit } => TaskScreenCmd::Scroll {
      delta,
      unit: match unit {
        screen::ScrollUnit::Line => ScrollUnit::Line,
        screen::ScrollUnit::HalfScreen => ScrollUnit::HalfScreen,
        screen::ScrollUnit::Screen => ScrollUnit::Screen,
      },
    },
    ScreenCommand::CopyEnter => TaskScreenCmd::CopyEnter,
    ScreenCommand::CopyLeave => TaskScreenCmd::CopyLeave,
    ScreenCommand::CopyMove { dir } => TaskScreenCmd::CopyMove {
      dir: match dir {
        screen::CopyMove::Up => CopyMove::Up,
        screen::CopyMove::Down => CopyMove::Down,
        screen::CopyMove::Left => CopyMove::Left,
        screen::CopyMove::Right => CopyMove::Right,
      },
    },
    ScreenCommand::CopySelect => TaskScreenCmd::CopyBeginSelection,
    ScreenCommand::CopyYank => TaskScreenCmd::CopyYank,
    ScreenCommand::ScrollToBottom => TaskScreenCmd::ScrollToBottom,
  }
}

#[cfg(test)]
mod tests {
  use std::{sync::Arc, time::Duration};

  use tokio::{io::duplex, time::timeout};

  use crate::{
    config::config::Config,
    dekit::server::{Connections, ServerCtx, dispatch_connection},
    kernel::{
      kernel::Kernel,
      kernel_message::{KernelCommand, TaskContext, TaskSelector},
      task::{TaskDef, TaskId},
      task_key::TaskKey,
      task_path::TaskPath,
    },
    protocol::{
      Bye, ConnReceiver, ConnSender, CtlMsg, Msg, Request, RpcRequest, codes,
      ctl::{GeometryParams, Hello, InputDialect, local_hello},
    },
    term::{Geometry, TermEvent},
  };

  /// The next `Out` frame, or None if the session ended first.
  async fn next_out(receiver: &mut ConnReceiver) -> Option<Vec<u8>> {
    loop {
      match receiver.recv().await {
        Some(Ok(Msg::Out(bytes))) => return Some(bytes.to_vec()),
        Some(Ok(Msg::Ctl(CtlMsg::Response(response)))) => {
          assert!(response.error.is_none(), "{:?}", response.error);
        }
        Some(Ok(Msg::Ctl(_))) => (),
        Some(Err(_)) | None => return None,
      }
    }
  }

  /// Reads `Out` frames until one contains `needle`.
  async fn wait_for(receiver: &mut ConnReceiver, needle: &[u8]) -> bool {
    wait_for_within(receiver, needle, Duration::from_secs(2)).await
  }

  async fn wait_for_within(
    receiver: &mut ConnReceiver,
    needle: &[u8],
    limit: Duration,
  ) -> bool {
    timeout(limit, async {
      let mut out = Vec::new();
      while let Some(frame) = next_out(receiver).await {
        out.extend(frame);
        if out.windows(needle.len()).any(|w| w == needle) {
          return true;
        }
      }
      false
    })
    .await
    .unwrap()
  }

  /// A client attached to `target` through a served connection.
  async fn attach(
    pc: &TaskContext,
    config: &Arc<Config>,
    target: &str,
    until_exit: bool,
  ) -> (ConnSender, ConnReceiver, tokio::task::JoinHandle<()>) {
    let ctx = ServerCtx::local(pc.clone(), config.clone());
    attach_through(&ctx, local_hello(), target, until_exit, 64 * 1024, None)
      .await
  }

  /// `attach` over a pipe of `buffer` bytes, with `fd` standing in for
  /// the socket fd, from a client that says `hello` of itself.
  async fn attach_through(
    ctx: &Arc<ServerCtx>,
    hello: Hello,
    target: &str,
    until_exit: bool,
    buffer: usize,
    fd: Option<i32>,
  ) -> (ConnSender, ConnReceiver, tokio::task::JoinHandle<()>) {
    let request = RpcRequest::Attach {
      target: target.parse().unwrap(),
      geometry: GeometryParams::of(Geometry::cells(80, 24)),
      until_exit,
      caps: None,
      name: None,
      stay: false,
    };
    serve_request(ctx, hello, request, buffer, fd).await
  }

  /// A connection that makes `request` first, over a pipe of `buffer`
  /// bytes.
  async fn serve_request(
    ctx: &Arc<ServerCtx>,
    hello: Hello,
    request: RpcRequest,
    buffer: usize,
    fd: Option<i32>,
  ) -> (ConnSender, ConnReceiver, tokio::task::JoinHandle<()>) {
    let (client, server) = duplex(buffer);
    let (client_read, client_write) = tokio::io::split(client);
    let (server_read, server_write) = tokio::io::split(server);
    let session = tokio::spawn(dispatch_connection(
      ctx.clone(),
      Connections::register(ctx),
      ConnSender::new(server_write),
      ConnReceiver::new(server_read),
      fd,
      None,
    ));
    let mut sender = ConnSender::new(client_write);
    let mut receiver = ConnReceiver::new(client_read);
    sender.send_ctl(CtlMsg::Hello(hello)).await.unwrap();
    assert!(matches!(
      receiver.recv_ctl().await.unwrap(),
      CtlMsg::Hello(_)
    ));
    let (method, params) = request.to_wire();
    sender
      .send_ctl(CtlMsg::Request(Request {
        id: 1,
        method,
        params,
      }))
      .await
      .unwrap();
    (sender, receiver, session)
  }

  async fn finish(
    pc: TaskContext,
    sender: ConnSender,
    receiver: ConnReceiver,
    session: tokio::task::JoinHandle<()>,
    kernel: tokio::task::JoinHandle<()>,
  ) {
    // Dropping the client ends the session.
    drop(sender);
    drop(receiver);
    timeout(Duration::from_secs(2), session)
      .await
      .unwrap()
      .unwrap();
    pc.send(KernelCommand::Quit);
    timeout(Duration::from_secs(2), kernel)
      .await
      .unwrap()
      .unwrap();
  }

  #[tokio::test]
  async fn until_exit_ends_the_attach_when_the_task_is_not_active() {
    use crate::{
      protocol::codes,
      task::process_task::{RunCx, process_task},
    };

    let config = Arc::new(Config::make_default());
    let mut kernel = Kernel::new();
    let pc = kernel.context();
    // Never started: the task sits Idle, which `until_exit` treats as
    // already finished.
    let task = process_task(
      &RunCx::of(&config),
      pc.alloc_id(),
      Some(TaskKey::default_space(TaskPath::new("oneshot").unwrap())),
      crate::test_util::def("{cmd: [sh, -c, 'true']}"),
    )
    .unwrap();
    kernel.register_task_registration(task).unwrap();
    let kernel_handle = tokio::spawn(kernel.run());

    let (sender, mut receiver, session) =
      attach(&pc, &config, "oneshot", true).await;

    let bye = timeout(Duration::from_secs(2), async {
      loop {
        match receiver.recv().await {
          Some(Ok(Msg::Ctl(CtlMsg::Bye(bye)))) => return Some(bye.code),
          Some(Ok(_)) => (),
          Some(Err(_)) | None => return None,
        }
      }
    })
    .await
    .unwrap();
    assert_eq!(bye.as_deref(), Some(codes::TASK_EXITED));

    finish(pc, sender, receiver, session, kernel_handle).await;
  }

  /// The runner quits while a `run` is in the foreground: the kernel's
  /// last step sends the exit verdict, then the connections are told to
  /// close, and the session can find both waiting. The run ends with
  /// its task's state, never as a plain close. Frozen, the session
  /// leaves the verdict unread, so the close is sure to find it waiting.
  #[tokio::test]
  async fn until_exit_keeps_the_verdict_sent_as_the_runner_quits() {
    use crate::{
      kernel::task::{Effects, ExitInfo, Task, TaskCmd},
      task::task_screen::{ScreenNotify, TaskScreenCmd},
      term::{Frame, ScreenHandle, Size},
    };
    use tokio::sync::mpsc::UnboundedSender;

    /// A task with a screen that keeps its observers, as a process
    /// does; it starts and stops at once.
    struct ScreenStub {
      sinks: Vec<UnboundedSender<ScreenNotify>>,
    }
    impl Task for ScreenStub {
      fn handle_cmd(&mut self, cmd: TaskCmd, fx: &mut Effects) {
        match cmd {
          TaskCmd::Start(_) => fx.started(),
          TaskCmd::Stop | TaskCmd::Kill => fx.stopped(ExitInfo::code(0)),
          TaskCmd::Msg(msg) => {
            if let Ok(cmd) = msg.downcast::<TaskScreenCmd>()
              && let TaskScreenCmd::Attach { sink, .. } = *cmd
            {
              self.sinks.push(sink);
            }
          }
          TaskCmd::Freeze(_) | TaskCmd::Thaw => (),
        }
      }
    }

    let config = Arc::new(Config::make_default());
    for _ in 0..5 {
      let mut kernel = Kernel::new();
      let pc = kernel.context();
      // Started at once; its stop lands as soon as the quit asks for it.
      kernel.register_task(
        TaskDef {
          path: Some(TaskPath::new("fg").unwrap()),
          pinned: true,
          vt: Some(ScreenHandle::new(Frame::empty(Size::default()))),
          ..TaskDef::default()
        },
        |_| Box::new(ScreenStub { sinks: Vec::new() }),
      );
      let kernel_handle = tokio::spawn(kernel.run());
      let ctx = ServerCtx::local(pc.clone(), config.clone());
      let (sender, mut receiver, session) =
        attach_through(&ctx, local_hello(), "fg", true, 64 * 1024, None).await;
      // The ok is written from the session loop: its wait for the exit
      // is in the kernel's queue ahead of the quit.
      let attached = timeout(Duration::from_secs(2), async {
        loop {
          match receiver.recv().await {
            Some(Ok(Msg::Ctl(CtlMsg::Response(response)))) => {
              return response.error.is_none();
            }
            Some(Ok(_)) => (),
            Some(Err(_)) | None => return false,
          }
        }
      })
      .await
      .unwrap();
      assert!(attached);
      drop(ctx.connections.freeze_all().await);
      pc.send(KernelCommand::Quit);
      timeout(Duration::from_secs(2), kernel_handle)
        .await
        .unwrap()
        .unwrap();
      ctx.connections.close_all(Duration::from_millis(500)).await;
      let bye = wait_for_bye(&mut receiver).await.expect("a bye");
      assert_eq!(bye.code, codes::TASK_EXITED);
      assert_eq!(bye.state.map(|state| state.state).as_deref(), Some("idle"));
      drop(sender);
      drop(receiver);
      timeout(Duration::from_secs(2), session)
        .await
        .unwrap()
        .unwrap();
    }
  }

  #[tokio::test]
  async fn clients_without_atch2_are_served_the_first_dialect() {
    let config = Arc::new(Config::make_default());
    let (pc, _, kernel_handle) = screen_kernel("Tasks");
    let ctx = ServerCtx::local(pc.clone(), config.clone());
    // A client from before the feature.
    let hello = Hello {
      features: vec![],
      ..local_hello()
    };
    let (mut sender, mut receiver, session) =
      attach_through(&ctx, hello, "shown", false, 64 * 1024, None).await;
    assert!(next_out(&mut receiver).await.is_some());
    // Its resizes come in the first dialect and still work.
    sender
      .send_ctl(CtlMsg::Event(
        InputDialect::Input.input_event(&TermEvent::resize(100, 30)),
      ))
      .await
      .unwrap();
    assert!(wait_for(&mut receiver, b"100x30").await);
    finish(pc, sender, receiver, session, kernel_handle).await;
  }

  /// Reads frames until a `copy` event arrives, returning its text.
  #[cfg(not(windows))]
  async fn wait_for_copy(receiver: &mut ConnReceiver) -> Option<String> {
    use crate::protocol::ctl::{CopyEvent, EVENT_COPY};
    timeout(Duration::from_secs(2), async {
      loop {
        match receiver.recv().await {
          Some(Ok(Msg::Ctl(CtlMsg::Event(event))))
            if event.name == EVENT_COPY =>
          {
            let copy: CopyEvent =
              serde_json::from_value(event.params).expect("copy event params");
            return Some(copy.text);
          }
          Some(Ok(_)) => (),
          Some(Err(_)) | None => return None,
        }
      }
    })
    .await
    .unwrap()
  }

  async fn wait_for_bye(receiver: &mut ConnReceiver) -> Option<Bye> {
    timeout(Duration::from_secs(2), async {
      loop {
        match receiver.recv().await {
          Some(Ok(Msg::Ctl(CtlMsg::Bye(bye)))) => return Some(bye),
          Some(Ok(_)) => (),
          Some(Err(_)) | None => return None,
        }
      }
    })
    .await
    .unwrap()
  }

  #[tokio::test]
  async fn a_client_that_stops_reading_still_freezes() {
    let config = Arc::new(Config::make_default());
    let (pc, _, kernel_handle) = screen_kernel(&"Tasks ".repeat(300));
    let ctx = ServerCtx::local(pc.clone(), config.clone());
    // A pipe far smaller than a paint of the screen.
    let (_sender, _receiver, session) =
      attach_through(&ctx, local_hello(), "shown", false, 256, Some(7)).await;
    // From here on the client reads nothing. Once the paint is stuck in
    // the pipe, the freeze still comes back, carrying the rest.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let frozen = loop {
      let reply = ctx.connections.freeze_all().await.pop().unwrap();
      let frozen = timeout(Duration::from_secs(1), reply)
        .await
        .expect("froze in time")
        .unwrap()
        .expect("carried");
      if !frozen.buffered_output.is_empty() {
        break frozen;
      }
      ctx.connections.thaw_all();
      assert!(
        std::time::Instant::now() < deadline,
        "the paint never stuck"
      );
      tokio::time::sleep(Duration::from_millis(10)).await;
    };
    match frozen.kind {
      crate::upgrade::snapshot::ConnectionKind::Attach { width, .. } => {
        assert_eq!(width, 80)
      }
      kind => panic!("expected an attach session, got {kind:?}"),
    }

    session.abort();
    pc.send(KernelCommand::Quit);
    timeout(Duration::from_secs(2), kernel_handle)
      .await
      .unwrap()
      .unwrap();
  }

  /// A task whose screen shows `text`, and tells each observer to paint
  /// it as it attaches.
  fn screen_kernel(
    text: &str,
  ) -> (TaskContext, TaskId, tokio::task::JoinHandle<()>) {
    let (pc, ids, kernel) = screens_kernel(&[("shown", text)]);
    (pc, ids[0], kernel)
  }

  /// `screen_kernel` with a task at each path, showing its text.
  fn screens_kernel(
    screens: &[(&str, &str)],
  ) -> (TaskContext, Vec<TaskId>, tokio::task::JoinHandle<()>) {
    use crate::{
      kernel::task::{Effects, ExitInfo, Task, TaskCmd},
      task::task_screen::{ScreenNotify, TaskScreenCmd},
      term::{Screen, ScreenHandle, Size},
    };

    /// Keeps its observers, as a screen does; a resize redraws it with
    /// the size it asks for after `text`.
    struct Painted {
      sinks: Vec<tokio::sync::mpsc::UnboundedSender<ScreenNotify>>,
      text: String,
      vt: ScreenHandle,
    }
    impl Task for Painted {
      fn handle_cmd(&mut self, cmd: TaskCmd, fx: &mut Effects) {
        match cmd {
          TaskCmd::Start(_) => fx.started(),
          TaskCmd::Stop | TaskCmd::Kill => fx.stopped(ExitInfo::code(0)),
          TaskCmd::Msg(msg) => {
            match msg.downcast::<TaskScreenCmd>().map(|cmd| *cmd) {
              Ok(TaskScreenCmd::Attach { sink, .. }) => {
                let _ = sink.send(ScreenNotify::Attached);
                self.sinks.push(sink);
              }
              // A resize repaints, as a program redraws on one.
              Ok(TaskScreenCmd::Input { event, .. }) => {
                if let TermEvent::Resize(geometry) = event {
                  let size = geometry.size;
                  let text =
                    format!("{} {}x{}", self.text, size.width, size.height);
                  self.vt.publish(painted(&text));
                }
                for sink in &self.sinks {
                  let _ = sink.send(ScreenNotify::Render);
                }
              }
              Ok(_) | Err(_) => (),
            }
          }
          TaskCmd::Freeze(_) | TaskCmd::Thaw => (),
        }
      }
    }

    fn painted(text: &str) -> crate::term::Frame {
      let mut screen = Screen::new(
        Size {
          width: 80,
          height: 24,
        },
        0,
      );
      screen.process(text.as_bytes());
      screen.frame()
    }

    let mut kernel = Kernel::new();
    let pc = kernel.context();
    let ids = screens
      .iter()
      .map(|(path, text)| {
        let vt = ScreenHandle::new(painted(text));
        let text = text.to_string();
        kernel.register_task(
          TaskDef {
            path: Some(TaskPath::new(*path).unwrap()),
            vt: Some(vt.clone()),
            ..TaskDef::default()
          },
          |_| {
            Box::new(Painted {
              sinks: Vec::new(),
              text,
              vt,
            })
          },
        )
      })
      .collect();
    (pc, ids, tokio::spawn(kernel.run()))
  }

  /// An `attach` of `target` as the view `name`.
  async fn attach_view(
    ctx: &Arc<ServerCtx>,
    target: &str,
    name: &str,
    stay: bool,
  ) -> (ConnSender, ConnReceiver, tokio::task::JoinHandle<()>) {
    let request = RpcRequest::Attach {
      target: target.parse().unwrap(),
      geometry: GeometryParams::of(Geometry::cells(80, 24)),
      until_exit: false,
      caps: None,
      name: Some(name.to_string()),
      stay,
    };
    serve_request(ctx, local_hello(), request, 64 * 1024, None).await
  }

  /// The answer to `request`, made on a connection of its own.
  async fn answer(
    ctx: &Arc<ServerCtx>,
    request: RpcRequest,
  ) -> Result<serde_json::Value, crate::protocol::RpcError> {
    let (sender, mut receiver, session) =
      serve_request(ctx, local_hello(), request, 64 * 1024, None).await;
    let response = timeout(Duration::from_secs(2), async {
      loop {
        if let CtlMsg::Response(response) = receiver.recv_ctl().await.unwrap() {
          return response;
        }
      }
    })
    .await
    .unwrap();
    drop((sender, receiver));
    let _ = timeout(Duration::from_secs(2), session).await;
    match response.error {
      Some(error) => Err(error),
      None => Ok(response.result.unwrap_or_default()),
    }
  }

  /// The attach response: its error code, if it failed.
  async fn attach_error(receiver: &mut ConnReceiver) -> Option<String> {
    timeout(Duration::from_secs(2), async {
      loop {
        if let CtlMsg::Response(response) = receiver.recv_ctl().await.unwrap() {
          return response.error.map(|error| error.code);
        }
      }
    })
    .await
    .unwrap()
  }

  fn switch(name: &str, target: &str) -> RpcRequest {
    RpcRequest::ViewSwitch {
      name: name.to_string(),
      target: target.parse().unwrap(),
    }
  }

  #[tokio::test]
  async fn a_view_switches_to_another_task_in_place() {
    let config = Arc::new(Config::make_default());
    let (pc, ids, kernel_handle) =
      screens_kernel(&[("alpha", "Alpha"), ("bravo", "Bravo")]);
    let ctx = ServerCtx::local(pc.clone(), config);
    let (sender, mut receiver, session) =
      attach_view(&ctx, "alpha", "ide", false).await;
    assert!(wait_for(&mut receiver, b"Alpha").await);
    let listed = answer(&ctx, RpcRequest::Views {}).await.unwrap();
    assert_eq!(
      listed,
      serde_json::json!({"views": [
        {"name": "ide", "task": {"id": ids[0].0, "path": "alpha"}},
      ]})
    );

    answer(&ctx, switch("ide", "bravo")).await.unwrap();
    assert!(wait_for(&mut receiver, b"Bravo").await);
    assert!(!session.is_finished());
    let listed = answer(&ctx, RpcRequest::Views {}).await.unwrap();
    assert_eq!(listed["views"][0]["task"]["path"], "bravo");
    // Switching to what it shows changes nothing.
    answer(&ctx, switch("ide", "bravo")).await.unwrap();

    let unknown = answer(&ctx, switch("nobody", "alpha")).await.unwrap_err();
    assert_eq!(unknown.code, codes::NO_MATCH);
    let missing = answer(&ctx, switch("ide", "charlie")).await.unwrap_err();
    assert_eq!(missing.code, codes::NO_MATCH);
    finish(pc, sender, receiver, session, kernel_handle).await;
  }

  #[tokio::test]
  async fn a_name_is_held_by_one_view_at_a_time() {
    let config = Arc::new(Config::make_default());
    let (pc, _, kernel_handle) = screens_kernel(&[("alpha", "Alpha")]);
    let ctx = ServerCtx::local(pc.clone(), config);
    let (first_tx, mut first_rx, first) =
      attach_view(&ctx, "alpha", "ide", false).await;
    assert_eq!(attach_error(&mut first_rx).await, None);
    let (_second_tx, mut second_rx, _second) =
      attach_view(&ctx, "alpha", "ide", false).await;
    assert_eq!(
      attach_error(&mut second_rx).await.as_deref(),
      Some(codes::NAME_TAKEN)
    );
    let (_bad_tx, mut bad_rx, _bad) =
      attach_view(&ctx, "alpha", "an ide", false).await;
    assert_eq!(
      attach_error(&mut bad_rx).await.as_deref(),
      Some(codes::INVALID_PARAMS)
    );

    // The name goes with the session.
    drop((first_tx, first_rx));
    timeout(Duration::from_secs(2), first)
      .await
      .unwrap()
      .unwrap();
    let (sender, mut receiver, session) =
      attach_view(&ctx, "alpha", "ide", false).await;
    assert_eq!(attach_error(&mut receiver).await, None);
    finish(pc, sender, receiver, session, kernel_handle).await;
  }

  #[tokio::test]
  async fn view_detach_ends_the_view() {
    let config = Arc::new(Config::make_default());
    let (pc, _, kernel_handle) = screens_kernel(&[("alpha", "Alpha")]);
    let ctx = ServerCtx::local(pc.clone(), config);
    let (sender, mut receiver, session) =
      attach_view(&ctx, "alpha", "ide", false).await;
    assert!(wait_for(&mut receiver, b"Alpha").await);
    let detach = RpcRequest::ViewDetach {
      name: "ide".to_string(),
    };
    answer(&ctx, detach).await.unwrap();
    let bye = wait_for_bye(&mut receiver).await.expect("bye");
    assert_eq!(bye.code, codes::QUIT);
    assert!(!bye.message.is_empty());
    let listed = answer(&ctx, RpcRequest::Views {}).await.unwrap();
    assert_eq!(listed, serde_json::json!({"views": []}));
    finish(pc, sender, receiver, session, kernel_handle).await;
  }

  /// What the client is sent until it shows `needle`.
  async fn out_until(receiver: &mut ConnReceiver, needle: &[u8]) -> Vec<u8> {
    timeout(Duration::from_secs(2), async {
      let mut out = Vec::new();
      while !out.windows(needle.len()).any(|w| w == needle) {
        out.extend(next_out(receiver).await.expect("session ended"));
      }
      out
    })
    .await
    .unwrap()
  }

  /// The first paint of a screen switched to clears what it does not
  /// cover, and only then.
  #[tokio::test]
  async fn a_switch_clears_what_the_new_screen_leaves_uncovered() {
    let config = Arc::new(Config::make_default());
    let (pc, _, kernel_handle) =
      screens_kernel(&[("alpha", "Alpha"), ("bravo", "Bravo")]);
    let ctx = ServerCtx::local(pc.clone(), config);
    let clear = crate::term::vt::emit::CLEAR_ALL.as_bytes();

    // As big as the screens: a change, painted over the old one.
    let (sender, mut receiver, session) =
      attach_view(&ctx, "alpha", "same", false).await;
    assert!(wait_for(&mut receiver, b"Alpha").await);
    answer(&ctx, switch("same", "bravo")).await.unwrap();
    let out = out_until(&mut receiver, b"Bravo").await;
    assert!(!out.windows(clear.len()).any(|w| w == clear));

    // Bigger than them (the test screens keep their 80x24).
    let request = RpcRequest::Attach {
      target: "alpha".parse().unwrap(),
      geometry: GeometryParams::of(Geometry::cells(100, 30)),
      until_exit: false,
      caps: None,
      name: Some("big".to_string()),
      stay: false,
    };
    let (big_tx, mut big_rx, big) =
      serve_request(&ctx, local_hello(), request, 64 * 1024, None).await;
    assert!(wait_for(&mut big_rx, b"Alpha").await);
    answer(&ctx, switch("big", "bravo")).await.unwrap();
    let out = out_until(&mut big_rx, b"Bravo").await;
    assert!(out.windows(clear.len()).any(|w| w == clear));

    drop((big_tx, big_rx));
    timeout(Duration::from_secs(2), big).await.unwrap().unwrap();
    finish(pc, sender, receiver, session, kernel_handle).await;
  }

  /// A request about a session frozen for an upgrade is answered at
  /// once, so the connection it came on can freeze too.
  #[tokio::test]
  async fn a_frozen_view_answers_busy() {
    let config = Arc::new(Config::make_default());
    let (pc, _, kernel_handle) =
      screens_kernel(&[("alpha", "Alpha"), ("bravo", "Bravo")]);
    let ctx = ServerCtx::local(pc.clone(), config);
    let (sender, mut receiver, session) =
      attach_view(&ctx, "alpha", "ide", false).await;
    assert!(wait_for(&mut receiver, b"Alpha").await);
    let reply = ctx.connections.freeze_all().await.pop().unwrap();
    timeout(Duration::from_secs(2), reply)
      .await
      .unwrap()
      .unwrap();

    let busy = answer(&ctx, switch("ide", "bravo")).await.unwrap_err();
    assert_eq!(busy.code, codes::BUSY);
    let detach = RpcRequest::ViewDetach {
      name: "ide".to_string(),
    };
    let busy = answer(&ctx, detach).await.unwrap_err();
    assert_eq!(busy.code, codes::BUSY);

    ctx.connections.thaw_all();
    answer(&ctx, switch("ide", "bravo")).await.unwrap();
    assert!(wait_for(&mut receiver, b"Bravo").await);
    finish(pc, sender, receiver, session, kernel_handle).await;
  }

  #[tokio::test]
  async fn a_staying_client_outlives_its_task() {
    let config = Arc::new(Config::make_default());
    let (pc, ids, kernel_handle) =
      screens_kernel(&[("alpha", "Alpha"), ("bravo", "Bravo")]);
    let ctx = ServerCtx::local(pc.clone(), config);
    let (sender, mut receiver, session) =
      attach_view(&ctx, "alpha", "ide", true).await;
    assert!(wait_for(&mut receiver, b"Alpha").await);

    pc.send(KernelCommand::Remove(TaskSelector::Id(ids[0]), None));
    assert!(wait_for(&mut receiver, b"The task was removed").await);
    let listed = answer(&ctx, RpcRequest::Views {}).await.unwrap();
    assert_eq!(listed, serde_json::json!({"views": [{"name": "ide"}]}));

    answer(&ctx, switch("ide", "bravo")).await.unwrap();
    assert!(wait_for(&mut receiver, b"Bravo").await);

    // Removed again, `q` leaves.
    pc.send(KernelCommand::Remove(TaskSelector::Id(ids[1]), None));
    assert!(wait_for(&mut receiver, b"The task was removed").await);
    let q = crate::term::key::Key::new(
      crate::term::key::KeyCode::Char('q'),
      crate::term::key::KeyMods::empty(),
    );
    let mut sender = sender;
    sender
      .send_ctl(CtlMsg::Event(
        InputDialect::Input.input_event(&TermEvent::Key(q)),
      ))
      .await
      .unwrap();
    let bye = wait_for_bye(&mut receiver).await.expect("bye");
    assert_eq!((bye.code.as_str(), bye.message.as_str()), (codes::QUIT, ""));
    finish(pc, sender, receiver, session, kernel_handle).await;
  }

  #[tokio::test]
  async fn a_client_that_does_not_stay_ends_with_its_task() {
    let config = Arc::new(Config::make_default());
    let (pc, ids, kernel_handle) = screens_kernel(&[("alpha", "Alpha")]);
    let ctx = ServerCtx::local(pc.clone(), config);
    let (sender, mut receiver, session) =
      attach_through(&ctx, local_hello(), "alpha", false, 64 * 1024, None)
        .await;
    assert!(wait_for(&mut receiver, b"Alpha").await);
    pc.send(KernelCommand::Remove(TaskSelector::Id(ids[0]), None));
    let bye = wait_for_bye(&mut receiver).await.expect("bye");
    assert_eq!(bye.message, "the screen closed");
    finish(pc, sender, receiver, session, kernel_handle).await;
  }

  #[tokio::test]
  async fn a_resumed_staying_session_goes_on_without_its_task() {
    let config = Arc::new(Config::make_default());
    let (pc, task, kernel_handle) = screen_kernel("Tasks");
    let (client, server) = duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client);
    let (server_read, server_write) = tokio::io::split(server);
    let ctx = ServerCtx::local(pc.clone(), config.clone());
    // Gone in the upgrade.
    let gone = TaskId(task.0 + 100);
    let attachment = super::Attachment {
      geometry: Geometry::cells(80, 24),
      until_exit: false,
      caps: None,
      name: Some("ide".to_string()),
      stay: true,
    };
    // Held again before the session runs.
    let named = super::reclaim(&ctx, &attachment, gone);
    let listed = answer(&ctx, RpcRequest::Views {}).await.unwrap();
    assert_eq!(listed["views"][0]["name"], "ide");
    let session = tokio::spawn(super::resume_session(
      ctx.clone(),
      super::SessionConn {
        reg: Connections::register(&ctx),
        fd: None,
        hello: crate::protocol::ctl::local_hello(),
        sender: ConnSender::new(server_write),
        receiver: ConnReceiver::new(server_read),
      },
      gone,
      attachment,
      named,
    ));
    let sender = ConnSender::new(client_write);
    let mut receiver = ConnReceiver::new(client_read);
    assert!(wait_for(&mut receiver, b"The task was removed").await);
    answer(&ctx, switch("ide", "shown")).await.unwrap();
    assert!(wait_for(&mut receiver, b"Tasks").await);
    finish(pc, sender, receiver, session, kernel_handle).await;
  }

  #[tokio::test]
  async fn a_resumed_session_resets_the_terminal_before_painting() {
    let config = Arc::new(Config::make_default());
    let (pc, task, kernel_handle) = screen_kernel("Tasks");
    let (client, server) = duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client);
    let (server_read, server_write) = tokio::io::split(server);
    let ctx = ServerCtx::local(pc.clone(), config.clone());
    let session = tokio::spawn(super::resume_session(
      ctx.clone(),
      super::SessionConn {
        reg: Connections::register(&ctx),
        fd: None,
        hello: crate::protocol::ctl::local_hello(),
        sender: ConnSender::new(server_write),
        receiver: ConnReceiver::new(server_read),
      },
      task,
      super::Attachment {
        geometry: Geometry::cells(80, 24),
        until_exit: false,
        caps: None,
        name: None,
        stay: false,
      },
      None,
    ));
    let mut sender = ConnSender::new(client_write);
    let mut receiver = ConnReceiver::new(client_read);

    let first = timeout(Duration::from_secs(2), next_out(&mut receiver))
      .await
      .unwrap()
      .expect("painted");
    assert!(
      first.starts_with(b"\x1b[0m\x1b[?25h\x1b[0 q"),
      "{:?}",
      String::from_utf8_lossy(&first)
    );
    // The sweep hides the cursor and paints the screen tinted as the
    // band crosses, then whole once it is done: a second of frames, so
    // this waits well past it.
    assert!(wait_for(&mut receiver, b"\x1b[?25l").await);
    assert!(wait_for(&mut receiver, b"48;2;").await);
    // The sweep paints cell by cell as the band passes; a resize, during
    // or after it, brings the next whole paint, which the painter must
    // be ready for.
    sender
      .send_ctl(CtlMsg::Event(
        InputDialect::Input.input_event(&TermEvent::resize(81, 24)),
      ))
      .await
      .unwrap();
    assert!(
      wait_for_within(&mut receiver, b"Tasks", Duration::from_secs(10)).await
    );

    finish(pc, sender, receiver, session, kernel_handle).await;
  }

  #[cfg(not(windows))]
  #[tokio::test]
  async fn screen_commands_drive_copy_mode_on_a_process() {
    use crate::{
      protocol::{Event, ScreenCommand, ctl::EVENT_SCREEN, screen},
      task::process_task::{RunCx, process_task},
    };

    let config = Arc::new(Config::make_default());
    let mut kernel = Kernel::new();
    let pc = kernel.context();
    let mut task = process_task(
      &RunCx::of(&config),
      pc.alloc_id(),
      Some(TaskKey::default_space(TaskPath::new("echo").unwrap())),
      crate::test_util::def("{cmd: [sh, -c, 'echo hello-copy; sleep 30']}"),
    )
    .unwrap();
    task.def.pinned = true;
    kernel.register_task_registration(task).unwrap();
    let kernel_handle = tokio::spawn(kernel.run());

    let (mut sender, mut receiver, session) =
      attach(&pc, &config, "echo", false).await;
    assert!(wait_for(&mut receiver, b"hello-copy").await);

    // Select the first cell of the top row and yank it: a `copy` event
    // comes back for the client to put on the clipboard.
    for command in [
      ScreenCommand::CopyEnter,
      ScreenCommand::Scroll {
        delta: 1,
        unit: screen::ScrollUnit::Screen,
      },
      ScreenCommand::CopySelect,
      ScreenCommand::CopyMove {
        dir: screen::CopyMove::Right,
      },
      ScreenCommand::CopyYank,
    ] {
      sender
        .send_ctl(CtlMsg::Event(Event {
          name: EVENT_SCREEN.to_string(),
          params: serde_json::to_value(command).unwrap(),
        }))
        .await
        .unwrap();
    }
    assert!(wait_for_copy(&mut receiver).await.is_some());

    // No SIGCHLD waiter in unit tests: remove the task so quit can finish.
    pc.send(KernelCommand::Remove(
      crate::kernel::kernel_message::TaskSelector::all(),
      None,
    ));
    finish(pc, sender, receiver, session, kernel_handle).await;
  }

  #[cfg(not(windows))]
  #[tokio::test]
  async fn direct_attach_forwards_activity_and_clears_progress_on_detach() {
    use crate::{
      protocol::ctl::{EVENT_NOTIFY, NotifyEvent, NotifyUrgency},
      task::process_task::{RunCx, process_task},
    };

    let config = Arc::new(Config::make_default());
    let mut kernel = Kernel::new();
    let pc = kernel.context();
    let script = concat!(
      "printf '\\033]7;file://host/work\\033\\\\",
      "\\033]9;4;1;65\\033\\\\",
      "\\033]1337;RequestAttention=once\\033\\\\",
      "\\033]99;i=n1:d=0:p=title:u=2;Alert\\033\\\\",
      "\\033]99;i=n1:d=1:p=body;Ready\\033\\\\",
      "\\007done-marker\\n'; sleep 30"
    );
    let mut task = process_task(
      &RunCx::of(&config),
      pc.alloc_id(),
      Some(TaskKey::default_space(TaskPath::new("sig").unwrap())),
      crate::test_util::def(
        &serde_json::json!({ "cmd": ["sh", "-c", script] }).to_string(),
      ),
    )
    .unwrap();
    task.def.pinned = true;
    kernel.register_task_registration(task).unwrap();
    let kernel_handle = tokio::spawn(kernel.run());

    let (sender, mut receiver, session) =
      attach(&pc, &config, "sig", false).await;

    let mut out = Vec::new();
    let mut notified: Option<NotifyEvent> = None;
    timeout(Duration::from_secs(3), async {
      while !(out
        .windows(b"done-marker".len())
        .any(|w| w == b"done-marker")
        && notified.is_some())
      {
        match receiver.recv().await {
          Some(Ok(Msg::Out(bytes))) => out.extend_from_slice(&bytes),
          Some(Ok(Msg::Ctl(CtlMsg::Event(ev)))) if ev.name == EVENT_NOTIFY => {
            notified = Some(serde_json::from_value(ev.params).unwrap());
          }
          Some(Ok(Msg::Ctl(_))) => (),
          other => panic!("unexpected attach msg: {other:?}"),
        }
      }
    })
    .await
    .unwrap();

    assert!(
      out
        .windows(b"\x1b]7;file://host/work\x1b\\".len())
        .any(|w| w == b"\x1b]7;file://host/work\x1b\\"),
      "missing OSC 7 in {:?}",
      String::from_utf8_lossy(&out)
    );
    assert!(
      out
        .windows(b"\x1b]9;4;1;65\x1b\\".len())
        .any(|w| w == b"\x1b]9;4;1;65\x1b\\"),
      "missing OSC 9;4 in {:?}",
      String::from_utf8_lossy(&out)
    );
    assert!(
      out
        .windows(b"\x1b]1337;RequestAttention=once\x1b\\".len())
        .any(|w| w == b"\x1b]1337;RequestAttention=once\x1b\\"),
      "missing OSC 1337 in {:?}",
      String::from_utf8_lossy(&out)
    );
    assert!(out.contains(&0x07), "missing BEL");
    assert_eq!(
      notified,
      Some(NotifyEvent {
        title: "Alert".to_string(),
        body: "Ready".to_string(),
        urgency: NotifyUrgency::Critical,
      })
    );

    // Ending the session while progress is active emits OSC 9;4;0 cleanup.
    pc.send(KernelCommand::Remove(
      crate::kernel::kernel_message::TaskSelector::all(),
      None,
    ));
    let mut cleanup = Vec::new();
    timeout(Duration::from_secs(2), async {
      while let Some(Ok(msg)) = receiver.recv().await {
        match msg {
          Msg::Out(bytes) => cleanup.extend_from_slice(&bytes),
          Msg::Ctl(CtlMsg::Bye(_)) => break,
          Msg::Ctl(_) => (),
        }
      }
    })
    .await
    .unwrap();
    assert!(
      cleanup
        .windows(b"\x1b]9;4;0\x1b\\".len())
        .any(|w| w == b"\x1b]9;4;0\x1b\\"),
      "missing progress cleanup in {:?}",
      String::from_utf8_lossy(&cleanup)
    );
    finish(pc, sender, receiver, session, kernel_handle).await;
  }

  #[cfg(not(windows))]
  #[tokio::test]
  async fn watch_receives_signals_from_unattached_background_task() {
    use crate::{
      protocol::{
        ctl::{NotifyEvent, NotifyUrgency},
        rpc::{
          EVENT_TASK_BELL, EVENT_TASK_NOTIFY, EVENT_TASK_PROGRESS, EVENT_TASKS,
          RpcProgress, RpcProgressState, TaskBellEvent, TaskNotifyEvent,
          TaskProgressEvent,
        },
      },
      task::process_task::{RunCx, process_task},
    };

    let config = Arc::new(Config::make_default());
    let mut kernel = Kernel::new();
    let pc = kernel.context();
    let task_id = pc.alloc_id();
    let script = concat!(
      "sleep 0.1; ",
      "printf '\\007'; ",
      "printf '\\033]1337;RequestAttention=yes\\033\\\\'; ",
      "printf '\\033]1337;RequestAttention=no\\033\\\\'; ",
      "printf '\\033]777;notify;BG;Finished\\033\\\\'; ",
      "printf '\\033]9;4;1;42\\033\\\\'; ",
      "sleep 0.05; ",
      "printf '\\033]9;4;3\\033\\\\'; ",
      "sleep 0.05; ",
      "printf '\\033]9;4;0\\033\\\\'; ",
      "sleep 30"
    );
    let mut task = process_task(
      &RunCx::of(&config),
      task_id,
      Some(TaskKey::default_space(TaskPath::new("bg").unwrap())),
      crate::test_util::def(
        &serde_json::json!({ "cmd": ["sh", "-c", script] }).to_string(),
      ),
    )
    .unwrap();
    task.def.pinned = true;
    kernel.register_task_registration(task).unwrap();
    let kernel_handle = tokio::spawn(kernel.run());

    let ctx = ServerCtx::local(pc.clone(), config.clone());
    let (client, server) = duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client);
    let (server_read, server_write) = tokio::io::split(server);
    let session = tokio::spawn(dispatch_connection(
      ctx.clone(),
      Connections::register(&ctx),
      ConnSender::new(server_write),
      ConnReceiver::new(server_read),
      None,
      None,
    ));
    let mut sender = ConnSender::new(client_write);
    let mut receiver = ConnReceiver::new(client_read);
    sender.send_ctl(CtlMsg::Hello(local_hello())).await.unwrap();
    assert!(matches!(
      receiver.recv_ctl().await.unwrap(),
      CtlMsg::Hello(_)
    ));
    let (method, params) = RpcRequest::Watch { target: None }.to_wire();
    sender
      .send_ctl(CtlMsg::Request(Request {
        id: 1,
        method,
        params,
      }))
      .await
      .unwrap();

    let mut saw_tasks = false;
    let mut bells = Vec::new();
    let mut notifies = Vec::new();
    let mut progresses = Vec::new();
    timeout(Duration::from_secs(3), async {
      while !(saw_tasks
        && bells.len() >= 2
        && !notifies.is_empty()
        && progresses.len() >= 3)
      {
        match receiver.recv_ctl().await.unwrap() {
          CtlMsg::Event(ev) if ev.name == EVENT_TASKS => saw_tasks = true,
          CtlMsg::Event(ev) if ev.name == EVENT_TASK_BELL => {
            bells.push(
              serde_json::from_value::<TaskBellEvent>(ev.params).unwrap(),
            );
          }
          CtlMsg::Event(ev) if ev.name == EVENT_TASK_NOTIFY => {
            notifies.push(
              serde_json::from_value::<TaskNotifyEvent>(ev.params).unwrap(),
            );
          }
          CtlMsg::Event(ev) if ev.name == EVENT_TASK_PROGRESS => {
            progresses.push(
              serde_json::from_value::<TaskProgressEvent>(ev.params).unwrap(),
            );
          }
          _ => (),
        }
      }
    })
    .await
    .unwrap();

    // BEL + RequestAttention=yes -> 2 bells (RequestAttention=no does not ring).
    assert_eq!(
      bells,
      vec![TaskBellEvent { id: task_id }, TaskBellEvent { id: task_id }]
    );
    assert_eq!(
      notifies,
      vec![TaskNotifyEvent {
        id: task_id,
        notify: NotifyEvent {
          title: "BG".to_string(),
          body: "Finished".to_string(),
          urgency: NotifyUrgency::Normal,
        },
      }]
    );
    assert_eq!(
      progresses,
      vec![
        TaskProgressEvent {
          id: task_id,
          progress: Some(RpcProgress {
            state: RpcProgressState::Normal,
            value: Some(42),
          }),
        },
        TaskProgressEvent {
          id: task_id,
          progress: Some(RpcProgress {
            state: RpcProgressState::Indeterminate,
            value: None,
          }),
        },
        TaskProgressEvent {
          id: task_id,
          progress: None,
        },
      ]
    );

    drop(sender);
    drop(receiver);
    let _ = session.await;
    pc.send(KernelCommand::Remove(
      crate::kernel::kernel_message::TaskSelector::all(),
      None,
    ));
    pc.send(KernelCommand::Quit);
    let _ = kernel_handle.await;
  }

  /// A watch is told each run start and end as it happens, and how the
  /// last run ended stays in the task's info.
  #[tokio::test]
  async fn watch_is_told_runs_starting_and_ending() {
    use crate::{
      kernel::{
        kernel_message::{TaskRegistration, TaskSelector, Verb},
        task::{ExitInfo, TaskCmd, TaskDef, TaskReport},
      },
      protocol::rpc::{
        EVENT_TASK, EVENT_TASK_EXIT, EVENT_TASK_START, EVENT_TASKS, RpcListed,
        RpcRunEnd, TaskExitEvent, TaskRunEvent,
      },
    };

    let config = Arc::new(Config::make_default());
    let kernel = Kernel::new();
    let pc = kernel.context();
    let task_id = pc.alloc_id();
    // Starts, then ends on its own with 3.
    let def = TaskDef {
      path: Some(TaskPath::new("fails").unwrap()),
      ..Default::default()
    };
    let _ack = pc.register_task(TaskRegistration::async_task(
      task_id,
      def,
      |ctx, mut receiver| async move {
        while let Some(cmd) = receiver.recv().await {
          if let TaskCmd::Start(run) = cmd {
            ctx.report(run.number, TaskReport::Started);
            ctx.report(run.number, TaskReport::Stopped(ExitInfo::code(3)));
          }
        }
      },
    ));
    let kernel_handle = tokio::spawn(kernel.run());

    let ctx = ServerCtx::local(pc.clone(), config.clone());
    let (client, server) = duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client);
    let (server_read, server_write) = tokio::io::split(server);
    let session = tokio::spawn(dispatch_connection(
      ctx.clone(),
      Connections::register(&ctx),
      ConnSender::new(server_write),
      ConnReceiver::new(server_read),
      None,
      None,
    ));
    let mut sender = ConnSender::new(client_write);
    let mut receiver = ConnReceiver::new(client_read);
    sender.send_ctl(CtlMsg::Hello(local_hello())).await.unwrap();
    assert!(matches!(
      receiver.recv_ctl().await.unwrap(),
      CtlMsg::Hello(_)
    ));
    let (method, params) = RpcRequest::Watch { target: None }.to_wire();
    sender
      .send_ctl(CtlMsg::Request(Request {
        id: 1,
        method,
        params,
      }))
      .await
      .unwrap();

    let mut started = Vec::new();
    let mut exit = None;
    let mut last = None;
    timeout(Duration::from_secs(3), async {
      while last.is_none() {
        let CtlMsg::Event(ev) = receiver.recv_ctl().await.unwrap() else {
          continue;
        };
        match ev.name.as_str() {
          // Started once the watch knows the task.
          EVENT_TASKS => pc.send(KernelCommand::Act(
            Verb::Start,
            TaskSelector::Id(task_id),
            None,
          )),
          EVENT_TASK_START => started
            .push(serde_json::from_value::<TaskRunEvent>(ev.params).unwrap()),
          EVENT_TASK_EXIT => {
            exit =
              Some(serde_json::from_value::<TaskExitEvent>(ev.params).unwrap());
          }
          // The task as it settled once its run ended.
          EVENT_TASK if exit.is_some() => {
            let listed: RpcListed = serde_json::from_value(ev.params).unwrap();
            last = Some((listed.info.run, listed.info.last));
          }
          _ => (),
        }
      }
    })
    .await
    .unwrap();

    let ended = RpcRunEnd {
      run: 1,
      exit_code: Some(3),
      signal: None,
      cause: None,
    };
    assert_eq!(
      started,
      vec![TaskRunEvent {
        id: task_id,
        run: 1
      }]
    );
    assert_eq!(
      exit,
      Some(TaskExitEvent {
        id: task_id,
        end: ended.clone(),
      })
    );
    assert!(!ended.ok() && !ended.asked());
    assert_eq!(last, Some((1, Some(ended))));

    drop(sender);
    drop(receiver);
    let _ = session.await;
    pc.send(KernelCommand::Quit);
    let _ = kernel_handle.await;
  }
}
