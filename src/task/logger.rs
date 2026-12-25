use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};

use crate::error::ResultLogger;
use crate::kernel::kernel_message::TaskContext;

/// How many writes may wait for the file. Tests fill it, in a debug build.
const MAX_WRITES: usize = if cfg!(test) { 16 } else { 256 };

pub struct LogSink {
  pub path: PathBuf,
  pub append: bool,
}

/// Where a task's output is logged; resolved per spawn because the path
/// template may name the pid.
#[derive(Clone, Debug)]
pub struct LogSpec {
  pub config: crate::config::task_log::TaskLogConfig,
  pub name: String,
}

impl LogSpec {
  pub fn resolve(&self, task_id: usize, pid: u32) -> Option<LogSink> {
    self
      .config
      .file_path(&self.name, task_id, pid)
      .map(|path| LogSink {
        path,
        append: self.config.mode() == crate::config::task_log::LogMode::Append,
      })
  }
}

enum LogMsg {
  /// What follows is of a new run: the file may have been removed.
  Reopen,
  /// The permit is its room, given back once it is written.
  Bytes(Bytes, OwnedSemaphorePermit),
  /// Answered once everything queued before it is on disk.
  Flush(oneshot::Sender<()>),
}

/// A file a task's output is logged to, written by a part of the task of
/// its own: a file that is stuck holds up no other. Nothing here waits for
/// it but `room` and `flush`.
pub struct TaskLog {
  path: PathBuf,
  sender: UnboundedSender<LogMsg>,
  room: Arc<Semaphore>,
  /// It was stuck as the run ended: the rest of the run is not logged.
  given_up: bool,
}

impl TaskLog {
  pub fn open(ctx: &TaskContext, sink: LogSink) -> TaskLog {
    let (sender, receiver) = mpsc::unbounded_channel();
    let path = sink.path.clone();
    ctx.spawn(logger_main(receiver, sink));
    let room = Arc::new(Semaphore::new(MAX_WRITES));
    TaskLog {
      path,
      sender,
      room,
      given_up: false,
    }
  }

  /// Opens the file again for a new run, which goes on at its end.
  pub fn reopen(&mut self) {
    self.given_up = false;
    let _ = self.sender.send(LogMsg::Reopen);
  }

  /// Drops what is written until it is opened again. The file stays this
  /// log's: a second one on it would truncate it, or write over it.
  pub fn give_up(&mut self) {
    self.given_up = true;
  }

  pub fn path(&self) -> &Path {
    &self.path
  }

  /// Whether it takes a `write` now: the file may be slower than the
  /// program. One given up on takes them all, and drops them.
  pub fn has_room(&self) -> bool {
    self.given_up || self.room.available_permits() > 0
  }

  /// Waits until it has room.
  pub async fn room(&self) {
    let _ = self.room.acquire().await;
  }

  /// Drops what it has no room for.
  pub fn write(&self, bytes: &[u8]) {
    if self.given_up {
      return;
    }
    if let Ok(room) = self.room.clone().try_acquire_owned() {
      let bytes = Bytes::copy_from_slice(bytes);
      let _ = self.sender.send(LogMsg::Bytes(bytes, room));
    }
  }

  /// Waits until everything written is on disk.
  pub async fn flush(&self) {
    let (tx, rx) = oneshot::channel();
    if self.sender.send(LogMsg::Flush(tx)).is_ok() {
      let _ = rx.await;
    }
  }
}

async fn logger_main(mut rx: UnboundedReceiver<LogMsg>, sink: LogSink) {
  // None while it can't be opened: the next start tries again.
  let mut file = open_log(&sink.path, sink.append).await;
  while let Some(msg) = rx.recv().await {
    match msg {
      LogMsg::Reopen => {
        flush(&mut file).await;
        file = open_log(&sink.path, true).await;
      }
      LogMsg::Bytes(bytes, _room) => {
        if let Some(file) = &mut file {
          file.write_all(&bytes).await.log_ignore();
        }
      }
      LogMsg::Flush(done) => {
        flush(&mut file).await;
        let _ = done.send(());
      }
    }
  }
  flush(&mut file).await;
}

async fn flush(file: &mut Option<File>) {
  if let Some(file) = file {
    file.flush().await.log_ignore();
  }
}

async fn open_log(path: &Path, append: bool) -> Option<File> {
  if let Some(parent) = path.parent() {
    tokio::fs::create_dir_all(parent).await.log_ignore();
  }
  let mut options = tokio::fs::OpenOptions::new();
  options.create(true).write(true).append(append);
  if !append {
    options.truncate(true);
  }
  options
    .open(path)
    .await
    .map_err(|e| log::warn!("Failed to open log file {path:?}: {e}"))
    .ok()
}
