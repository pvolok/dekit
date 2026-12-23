//! A value edited in the user's editor, inside the console: the editor
//! runs in a terminal of its own, through dekit's emulator, and its owner
//! draws the frames and hands it input. The editor is `$VISUAL`, else
//! `$EDITOR`, else `vi`, run by the shell as git does, so it may carry
//! arguments.

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use anyhow::Context;
use tokio::sync::mpsc;

use crate::error::ResultLogger;
use crate::kernel::task::ExitInfo;
use crate::process::{
  NativeProcess,
  input::Input,
  process::{Io, Process},
};
use crate::term::{
  Frame, Geometry, Screen, ScreenHandle, Size, key::Key, mouse::MouseEvent,
  screen::VtEvent, vt::emit,
};

/// The editor, open while this lives: dropping it ends the editor and
/// drops what was typed.
pub struct Editor {
  handle: ScreenHandle,
  ctl: mpsc::UnboundedSender<Ctl>,
}

enum Ctl {
  Key(Key),
  Paste(String),
  Mouse(MouseEvent),
  Resize(Size),
}

impl Editor {
  /// Opens the editor on a file holding `text`, named to end in
  /// `suffix`, on a screen of `size`. `on_render` is told each time it
  /// shows something new; `on_exit` gets the file as the editor left it,
  /// or why not, once it exits by itself.
  pub fn open(
    text: &str,
    suffix: &str,
    size: Size,
    on_render: impl Fn() + Send + Sync + 'static,
    on_exit: impl FnOnce(anyhow::Result<String>) + Send + 'static,
  ) -> anyhow::Result<Editor> {
    let (dir, path) = write_temp(text, suffix)?;
    let editor = editor();
    let (process, exited) = match start(&editor, &path, size) {
      Ok(started) => started,
      Err(err) => {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(err.context(format!("Can't run `{editor}`")));
      }
    };
    let handle = ScreenHandle::new(Frame::empty(size));
    let (ctl, rx) = mpsc::unbounded_channel();
    let session = Session {
      process,
      screen: Screen::new(size, 0),
      handle: handle.clone(),
      on_render: Box::new(on_render),
      input: Input::default(),
    };
    tokio::spawn(async move {
      let ended = session.run(rx, exited).await;
      let edited = ended.map(|exit| match exit {
        exit if exit.success() => std::fs::read_to_string(&path)
          .with_context(|| format!("Can't read {}", path.display())),
        ExitInfo {
          code: Some(code), ..
        } => Err(anyhow::anyhow!("`{editor}` exited with code {code}")),
        _ => Err(anyhow::anyhow!("`{editor}` was killed")),
      });
      // With whatever the editor left by the file: a swap file holds
      // the value too.
      let _ = std::fs::remove_dir_all(&dir);
      // None: closed, and nobody waits for it.
      if let Some(edited) = edited {
        on_exit(edited);
      }
    });
    Ok(Editor { handle, ctl })
  }

  /// The editor's screen as it is now.
  pub fn frame(&self) -> Arc<Frame> {
    self.handle.load()
  }

  /// Fits the editor's screen to `size`.
  pub fn resize(&self, size: Size) {
    if size != self.handle.load().size && size.width > 0 && size.height > 0 {
      let _ = self.ctl.send(Ctl::Resize(size));
    }
  }

  pub fn key(&self, key: Key) {
    let _ = self.ctl.send(Ctl::Key(key));
  }

  pub fn paste(&self, text: &str) {
    let _ = self.ctl.send(Ctl::Paste(text.to_string()));
  }

  /// A mouse event at the screen's own cells.
  pub fn mouse(&self, mouse: MouseEvent) {
    let _ = self.ctl.send(Ctl::Mouse(mouse));
  }
}

type Exited = Pin<Box<dyn Future<Output = ExitInfo> + Send>>;

/// How long a closed editor has to exit on its own.
const HANG_UP_GRACE: std::time::Duration =
  std::time::Duration::from_millis(500);

struct Session {
  process: NativeProcess,
  screen: Screen,
  handle: ScreenHandle,
  on_render: Box<dyn Fn() + Send + Sync>,
  input: Input,
}

impl Session {
  /// Runs until the editor exits, with how; `None` once its owner let
  /// go of it, and it is killed.
  async fn run(
    mut self,
    mut ctl: mpsc::UnboundedReceiver<Ctl>,
    mut exited: Exited,
  ) -> Option<ExitInfo> {
    let mut buf = vec![0u8; 16 * 1024];
    let mut events = Vec::new();
    let mut hung_up = false;
    loop {
      tokio::select! {
        io = self.process.io(Some(&mut buf), self.input.next()), if !hung_up => match io {
          Io::Read(Ok(n)) if n > 0 => {
            self.screen.process(&buf[..n]);
            self.screen.take_events(&mut events);
            for event in events.drain(..) {
              if let VtEvent::Reply(bytes) = event {
                self.input.reply(&bytes);
              }
            }
            self.publish();
          }
          // It let go of the terminal: it is gone, or soon will be.
          Io::Read(Ok(_) | Err(_)) => hung_up = true,
          Io::Written(Ok(n)) => self.input.taken(n),
          Io::Written(Err(_)) => self.input = Input::default(),
        },
        msg = ctl.recv() => match msg {
          Some(msg) => self.handle(msg),
          None => {
            self.close(exited).await;
            return None;
          }
        },
        exit = &mut exited => return Some(exit),
      }
    }
  }

  /// Hangs the editor up, as closing a terminal does, so it can tidy
  /// up; kills it if it is still there after a moment.
  async fn close(&mut self, exited: Exited) {
    #[cfg(unix)]
    self.process.send_signal(libc::SIGHUP, true).log_ignore();
    if tokio::time::timeout(HANG_UP_GRACE, exited).await.is_err() {
      self.process.kill(true).await.log_ignore();
    }
  }

  fn publish(&mut self) {
    if !self.screen.in_sync_update() {
      self.handle.publish(self.screen.frame());
      (self.on_render)();
    }
  }

  fn handle(&mut self, msg: Ctl) {
    let mut out = Vec::new();
    match msg {
      Ctl::Key(key) => self.screen.encode_key(&mut out, &key),
      Ctl::Paste(text) => {
        emit::paste(&mut out, &text, self.screen.bracketed_paste());
      }
      Ctl::Mouse(mouse) => self.screen.encode_mouse(&mut out, mouse),
      Ctl::Resize(size) => {
        self.screen.set_size(size.height, size.width);
        let winsize = Geometry::cells(size.width, size.height).winsize();
        self.process.resize(winsize).log_ignore();
        self.publish();
      }
    }
    self.input.typed(&out);
  }
}

/// Spawns the editor on `path` in a terminal of `size`, with what tells
/// when it exits.
#[cfg(unix)]
fn start(
  editor: &str,
  path: &Path,
  size: Size,
) -> anyhow::Result<(NativeProcess, Exited)> {
  use crate::kernel::task::TaskId;
  use crate::process::{
    process_spec::ProcessSpec,
    unix_processes_waiter::{UnixProcessesWaiter, exit_info},
  };

  let mut argv = crate::parse_shell::system_argv(&format!("{editor} \"$@\""));
  argv.extend([editor.to_string(), path.to_string_lossy().into_owned()]);
  let spec = ProcessSpec::from_argv(argv);
  let winsize = Geometry::cells(size.width, size.height).winsize();
  // The runner's reaper, when it is in this process, alone waits for
  // children; else the editor is waited for here.
  let reaper = UnixProcessesWaiter::installed();
  let (tx, mut rx) = mpsc::unbounded_channel();
  let on_exit = Box::new(move |exit| {
    let _ = tx.send(exit);
  });
  let process = NativeProcess::spawn(TaskId(0), &spec, winsize, on_exit)?;
  let exited: Exited = if reaper {
    Box::pin(async move { rx.recv().await.unwrap_or(ExitInfo::error()) })
  } else {
    let pid = rustix::process::Pid::from_raw(process.pid() as i32);
    Box::pin(async move {
      let wait = move || {
        let options = rustix::process::WaitOptions::empty();
        match rustix::process::waitpid(pid, options) {
          Ok(Some((_, status))) => exit_info(status),
          Ok(None) | Err(_) => ExitInfo::error(),
        }
      };
      let exit = tokio::task::spawn_blocking(wait).await;
      exit.unwrap_or(ExitInfo::error())
    })
  };
  Ok((process, exited))
}

#[cfg(windows)]
fn start(
  _editor: &str,
  _path: &Path,
  _size: Size,
) -> anyhow::Result<(NativeProcess, Exited)> {
  anyhow::bail!("an editor is not supported on Windows yet")
}

/// The editor's command line, as the shell takes it.
fn editor() -> String {
  ["VISUAL", "EDITOR"]
    .iter()
    .filter_map(std::env::var_os)
    .map(|editor| editor.to_string_lossy().into_owned())
    .find(|editor| !editor.trim().is_empty())
    .unwrap_or_else(|| "vi".to_string())
}

/// A new file holding `text`, in a directory of its own that is the
/// user's alone: a value may be a secret, and the editor may keep copies
/// of it by the file. Returns the directory and the file.
fn write_temp(text: &str, suffix: &str) -> anyhow::Result<(PathBuf, PathBuf)> {
  use std::sync::atomic::{AtomicU64, Ordering};
  static SEQ: AtomicU64 = AtomicU64::new(0);
  let seq = SEQ.fetch_add(1, Ordering::Relaxed);
  let name = format!("dekit-edit-{}-{seq}", std::process::id());
  let dir = std::env::temp_dir().join(name);
  #[cfg_attr(windows, allow(unused_mut))]
  let mut builder = std::fs::DirBuilder::new();
  #[cfg(unix)]
  std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
  builder
    .create(&dir)
    .with_context(|| format!("Can't create {}", dir.display()))?;
  let path = dir.join(format!("value{suffix}"));
  std::fs::write(&path, text)
    .with_context(|| format!("Can't create {}", path.display()))?;
  Ok((dir, path))
}

#[cfg(all(test, unix))]
mod tests {
  use super::*;

  fn size() -> Size {
    Size {
      width: 40,
      height: 10,
    }
  }

  async fn edited(editor: &str) -> anyhow::Result<String> {
    // SAFETY: nothing else in the tests reads it.
    unsafe { std::env::set_var("VISUAL", editor) };
    let (tx, rx) = tokio::sync::oneshot::channel();
    let _editor = Editor::open(
      "old\n",
      ".sh",
      size(),
      || (),
      |edited| {
        let _ = tx.send(edited);
      },
    )?;
    rx.await?
  }

  async fn until(done: impl Fn() -> bool) {
    for _ in 0..100 {
      if done() {
        return;
      }
      tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("not in time");
  }

  /// One test, as each sets `VISUAL`.
  #[tokio::test]
  async fn the_value_comes_back_and_nothing_stays() {
    assert_eq!(edited("printf 'new\\n' >").await.unwrap(), "new\n");
    assert!(edited("false").await.is_err());

    // An editor closed while it has a swap file by the value: the
    // directory goes with both.
    let note = std::env::temp_dir()
      .join(format!("dekit-edit-test-{}", std::process::id()));
    let script = format!(
      "sh -c 'touch \"$1.swp\"; echo \"$1\" > {}; sleep 30' sh",
      note.display()
    );
    unsafe { std::env::set_var("VISUAL", script) };
    let editor = Editor::open("secret", ".txt", size(), || (), |_| ()).unwrap();
    until(|| std::fs::read_to_string(&note).is_ok_and(|n| !n.is_empty())).await;
    let value = PathBuf::from(std::fs::read_to_string(&note).unwrap().trim());
    let _ = std::fs::remove_file(&note);
    let dir = value.parent().unwrap().to_path_buf();
    assert!(value.with_extension("txt.swp").exists());
    drop(editor);
    until(|| !dir.exists()).await;

    // One closed after it let go of its terminal is ended too. Only Linux
    // tells of that: on macOS the terminal stays while the editor does.
    let script = format!(
      "exec sh -c 'echo \"$1\" > {}; exec sleep 30 <&- >&- 2>&-' sh",
      note.display()
    );
    unsafe { std::env::set_var("VISUAL", script) };
    let editor = Editor::open("secret", ".txt", size(), || (), |_| ()).unwrap();
    until(|| std::fs::read_to_string(&note).is_ok_and(|n| !n.is_empty())).await;
    let value = PathBuf::from(std::fs::read_to_string(&note).unwrap().trim());
    let _ = std::fs::remove_file(&note);
    // Long enough to see the terminal go.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    drop(editor);
    let dir = value.parent().unwrap();
    until(|| !dir.exists()).await;
  }
}
