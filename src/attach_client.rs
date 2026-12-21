use anyhow::bail;
use tokio::io::AsyncWriteExt;

use crate::dekit::output::CliError;
use crate::protocol::{
  ConnReceiver, ConnSender, CtlMsg, Msg, Request, RpcRequest, client_handshake,
  codes,
  ctl::{
    CopyEvent, EVENT_COPY, EVENT_NOTIFY, GeometryParams, InputDialect,
    NotifyEvent,
  },
};
use crate::target::Target;
use crate::term::TermEvent;
use crate::term::vt::emit;
use crate::term_driver::TermDriver;

/// How an attach session came to an end.
pub enum AttachEnd {
  /// The client or runner closed the session; the task lives on.
  Detached,
  /// `until_exit`: the attached task's execution finished, with the
  /// final state the runner reported in the bye.
  TaskExited(Option<crate::protocol::RpcState>),
}

/// What the terminal attaches to, and how.
pub struct AttachArgs {
  pub target: Target,
  /// End when the task's execution finishes: the foreground `run`.
  pub until_exit: bool,
  /// Attach as the view of this name, for `dekit view`.
  pub name: Option<String>,
  /// Stay attached when the task is removed.
  pub stay: bool,
}

/// Attaches the local terminal to a task's screen until the session
/// ends.
pub async fn client_main(
  args: AttachArgs,
  mut sender: ConnSender,
  mut receiver: ConnReceiver,
) -> anyhow::Result<AttachEnd> {
  // The driver writes its probes at once; the terminal answers them
  // before anything else it sends, so the attach can carry what it can
  // show. The wait overlaps the socket handshake.
  let mut term_driver = TermDriver::create()?;
  let (server, probed) = tokio::join!(
    client_handshake(&mut sender, &mut receiver),
    term_driver.probe()
  );
  let server = server?;
  probed?;
  // A runner without the feature would drop them without a word.
  if (args.name.is_some() || args.stay)
    && !server.has(crate::protocol::rpc::FEATURE_VIEWS)
  {
    return Err(no_views().into());
  }
  let dialect = InputDialect::of(&server);
  let result =
    client_loop(&mut term_driver, args, dialect, sender, receiver).await;
  // Drop first: leaving the alternate screen restores the main screen,
  // so a foreground run's final output must be reprinted afterward to
  // survive on it.
  drop(term_driver);
  match result? {
    LoopEnd::Detached { why } => {
      if let Some(why) = why {
        eprintln!("dekit: {why}");
      }
      Ok(AttachEnd::Detached)
    }
    LoopEnd::TaskExited { state, screen } => {
      if let Some(screen) = screen {
        use std::io::Write;
        let mut stdout = std::io::stdout();
        let _ = stdout.write_all(screen.as_bytes());
        let _ = stdout.write_all(b"\n");
        let _ = stdout.flush();
      }
      Ok(AttachEnd::TaskExited(state))
    }
  }
}

/// What is said of a runner older than views.
pub fn no_views() -> CliError {
  CliError::new(
    "the runner is older than this dekit and has no views or `--stay`",
  )
  .with_code(codes::UNKNOWN_METHOD)
  .with_hint("Bring it up to date with `dekit runner upgrade`.")
}

enum LoopEnd {
  /// With what the runner said, when the session did not end at the
  /// client's asking.
  Detached { why: Option<String> },
  TaskExited {
    state: Option<crate::protocol::RpcState>,
    screen: Option<String>,
  },
}

async fn copy_to_clipboard(
  stdout: &mut tokio::io::Stdout,
  text: String,
  remote: bool,
) -> anyhow::Result<()> {
  let mut out = Vec::new();
  emit::osc52_copy(&mut out, &text);
  stdout.write_all(&out).await?;
  stdout.flush().await?;
  if !remote {
    tokio::task::spawn_blocking(move || crate::clipboard::copy(&text));
  }
  Ok(())
}

async fn client_loop(
  term_driver: &mut TermDriver,
  args: AttachArgs,
  dialect: InputDialect,
  mut sender: ConnSender,
  mut receiver: ConnReceiver,
) -> anyhow::Result<LoopEnd> {
  let (method, params) = RpcRequest::Attach {
    target: args.target,
    geometry: GeometryParams::of(term_driver.geometry()?),
    until_exit: args.until_exit,
    caps: Some(*term_driver.caps()),
    name: args.name,
    stay: args.stay,
  }
  .to_wire();
  sender
    .send_ctl(CtlMsg::Request(Request {
      id: 1,
      method,
      params,
    }))
    .await?;

  #[derive(Debug)]
  enum LocalEvent {
    ServerMsg(Option<anyhow::Result<Msg>>),
    TermEvent(std::io::Result<Option<TermEvent>>),
  }

  let mut stdout = tokio::io::stdout();
  let remote = crate::console::host::remote_terminal();
  let mut progress_active = false;

  loop {
    let event = tokio::select! {
      msg = receiver.recv() => LocalEvent::ServerMsg(msg),
      evt = term_driver.input() => LocalEvent::TermEvent(evt),
    };
    match event {
      LocalEvent::ServerMsg(msg) => match msg {
        Some(Ok(Msg::Out(bytes))) => {
          if update_progress_active(&bytes, &mut progress_active) {
            term_driver.set_clear_progress_on_drop(progress_active);
          }
          stdout.write_all(&bytes).await?;
          stdout.flush().await?;
        }
        Some(Ok(Msg::Ctl(msg))) => match msg {
          CtlMsg::Response(response) => {
            if let Some(error) = response.error {
              return Err(anyhow::Error::new(error).context("attach failed"));
            }
          }
          CtlMsg::Bye(bye) => {
            if bye.code == codes::QUIT {
              let _ = stdout.flush().await;
              return Ok(LoopEnd::Detached {
                why: (!bye.message.is_empty()).then_some(bye.message),
              });
            }
            if bye.code == codes::TASK_EXITED {
              let _ = stdout.flush().await;
              return Ok(LoopEnd::TaskExited {
                state: bye.state,
                screen: bye.screen,
              });
            }
            bail!("runner closed the session: {}", bye.code);
          }
          CtlMsg::Event(event) if event.name == EVENT_COPY => {
            match serde_json::from_value::<CopyEvent>(event.params) {
              Ok(copy) => {
                copy_to_clipboard(&mut stdout, copy.text, remote).await?
              }
              Err(err) => log::debug!("dropping copy event: {err}"),
            }
          }
          CtlMsg::Event(event) if event.name == EVENT_NOTIFY => {
            match serde_json::from_value::<NotifyEvent>(event.params) {
              Ok(notify) => {
                let mut out = Vec::new();
                term_driver.notify_protocol().emit(
                  &mut out,
                  &notify.title,
                  &notify.body,
                  notify.urgency.into(),
                );
                if !out.is_empty() {
                  stdout.write_all(&out).await?;
                  stdout.flush().await?;
                }
              }
              Err(err) => log::debug!("dropping notify event: {err}"),
            }
          }
          msg @ (CtlMsg::Hello(_) | CtlMsg::Request(_) | CtlMsg::Event(_)) => {
            log::debug!("ignoring runner message {msg:?}");
          }
        },
        Some(Err(err)) => return Err(err),
        None => bail!("lost the connection to the runner"),
      },
      LocalEvent::TermEvent(event) => match event? {
        Some(event) => {
          sender
            .send_ctl(CtlMsg::Event(dialect.input_event(&event)))
            .await?;
        }
        _ => break,
      },
    }
  }

  let _ = stdout.flush().await;

  Ok(LoopEnd::Detached { why: None })
}

/// Scans an `Out` chunk for `OSC 9;4;` progress sequences written by
/// `attach.rs` and updates whether progress is currently active on the
/// outer terminal. Returns `true` when `active` changed.
fn update_progress_active(bytes: &[u8], active: &mut bool) -> bool {
  const PREFIX: &[u8] = b"\x1b]9;4;";
  let mut next = *active;
  let mut i = 0;
  while let Some(pos) = bytes[i..]
    .windows(PREFIX.len())
    .position(|window| window == PREFIX)
  {
    let state_pos = i + pos + PREFIX.len();
    if let Some(&state) = bytes.get(state_pos) {
      next = state != b'0';
    }
    i = state_pos;
  }
  let changed = next != *active;
  *active = next;
  changed
}

#[cfg(test)]
mod tests {
  use super::update_progress_active;

  #[test]
  fn tracks_progress_active_across_out_frames() {
    let mut active = false;
    assert!(!update_progress_active(b"hello world", &mut active));
    assert!(!active);
    assert!(update_progress_active(
      b"foo\x1b]9;4;1;42\x1b\\bar",
      &mut active
    ));
    assert!(active);
    assert!(!update_progress_active(b"\x1b]9;4;3\x1b\\", &mut active));
    assert!(active);
    assert!(update_progress_active(b"\x1b]9;4;0\x1b\\", &mut active));
    assert!(!active);
    // Multiple transitions in one chunk settle on the last one.
    assert!(update_progress_active(
      b"\x1b]9;4;0\x1b\\\x1b]9;4;2;80\x1b\\",
      &mut active
    ));
    assert!(active);
  }
}
