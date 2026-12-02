//! The `logs` request. Without `follow` it is answered like any other
//! request. With it, like a wait, it is the last request on its
//! connection: the ok response carries the backlog, then each batch of
//! new records goes out as a `logs` event, until the client leaves or the
//! runner ends the session with a bye.

use std::{
  collections::{HashMap, VecDeque},
  io::Write,
  sync::Arc,
  time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;
use serde_json::Value;
use tokio::sync::mpsc::{UnboundedReceiver, error::TryRecvError};

use crate::{
  dekit::server::{ConnCtl, ServerCtx, SessionConn, carried, event, finish},
  kernel::{
    kernel_message::{SetTask, TaskContext, WatchedSet},
    logs::{Cursor, Item, LogStore, Record, RecordKind, Tail},
    task::TaskId,
  },
  protocol::{
    Bye, CtlMsg, RpcError, codes,
    rpc::{EVENT_LOGS, LogsResult, RpcLogKind, RpcLogRecord},
    wire::MAX_FRAME,
  },
  target::Target,
  upgrade::snapshot as snap,
};

/// Soft cap on the serialized records carried in one `logs` response or
/// `logs` event frame, keeping every frame well under `MAX_FRAME` (16 MiB).
pub(crate) const LOGS_BATCH_BYTES: usize = 4 * 1024 * 1024;

/// Ceiling for appending `open` lines after the last batch of regular
/// records, leaving ample room for the JSON envelope and `tasks` list.
const LOGS_OPEN_CEILING: usize = MAX_FRAME - 1024 * 1024;

/// What a `logs` request asked for, `follow` aside.
pub struct LogsParams {
  pub targets: Vec<Target>,
  pub lines: Option<usize>,
  pub since_ms: Option<u64>,
  pub after_seq: Option<u64>,
}

impl LogsParams {
  fn lines(&self) -> usize {
    self.lines.unwrap_or(usize::MAX)
  }

  fn since(&self) -> Option<SystemTime> {
    let ago = Duration::from_millis(self.since_ms?);
    SystemTime::now().checked_sub(ago)
  }
}

/// The tasks a request reads, with their names.
struct Set {
  ids: Vec<TaskId>,
  names: HashMap<TaskId, String>,
}

impl Set {
  fn new(tasks: Vec<SetTask>) -> Self {
    let ids = tasks.iter().map(|task| task.id).collect();
    let names = tasks.into_iter().map(|task| (task.id, task.name)).collect();
    Set { ids, names }
  }

  /// The names, in list order.
  fn listed(&self) -> Vec<String> {
    self.ids.iter().map(|id| self.name(*id)).collect()
  }

  /// Records are only read for the set's tasks: each has a name.
  fn name(&self, id: TaskId) -> String {
    self.names.get(&id).cloned().unwrap_or_default()
  }

  /// The tail's records, up to `budget` serialized bytes. When every
  /// record fits and `open` is set, the lines under way follow; when
  /// more records remain, `more` is set and the caller continues with
  /// `after_seq`.
  fn paged_result(&self, tail: &Tail, open: bool, budget: usize) -> LogsResult {
    let tasks = self.listed();
    let tasks_bytes = json_bytes(&tasks);
    let record_budget = budget.saturating_sub(tasks_bytes);
    let mut queue: VecDeque<RpcLogRecord> = tail
      .records
      .iter()
      .map(|record| self.record(record))
      .collect();
    let (mut records, mut used) = take_batch(&mut queue, record_budget);
    let more = !queue.is_empty();
    if !more && open {
      let open_ceiling = LOGS_OPEN_CEILING.saturating_sub(tasks_bytes);
      for (id, text) in &tail.open {
        let record = RpcLogRecord {
          seq: None,
          time_ms: None,
          task: self.name(*id),
          kind: RpcLogKind::Open { text: text.clone() },
        };
        let size = json_bytes(&record) + 1;
        if used + size > open_ceiling {
          break;
        }
        used += size;
        records.push(record);
      }
    }
    LogsResult {
      tasks,
      records,
      more,
    }
  }

  fn record(&self, record: &Record) -> RpcLogRecord {
    let kind = match &record.kind {
      RecordKind::Line(text) => RpcLogKind::Line { text: text.clone() },
      RecordKind::Started => RpcLogKind::Started,
      RecordKind::Exited(info) => RpcLogKind::Exited {
        code: info.code,
        signal: info.signal,
      },
    };
    let time = record.time.duration_since(UNIX_EPOCH).ok();
    RpcLogRecord {
      seq: Some(record.seq),
      time_ms: time.map(|time| time.as_millis() as u64),
      task: self.name(record.task),
      kind,
    }
  }

  fn item(&self, item: &Item) -> RpcLogRecord {
    match item {
      Item::Record(record) => self.record(record),
      Item::Dropped { task, count } => RpcLogRecord {
        seq: None,
        time_ms: None,
        task: self.name(*task),
        kind: RpcLogKind::Dropped { count: *count },
      },
    }
  }
}

/// The tasks the targets match now, and the watch that reports them again
/// as that changes. No match is an error, as for a wait.
async fn begin(
  pc: &TaskContext,
  params: &LogsParams,
) -> Result<(UnboundedReceiver<WatchedSet>, Set), RpcError> {
  let all = [Target::glob("**")];
  let targets = match &params.targets[..] {
    [] => &all[..],
    targets => targets,
  };
  let selectors = targets
    .iter()
    .map(|target| {
      target
        .selector()
        .map_err(|err| RpcError::new(codes::BAD_TARGET, err.to_string()))
    })
    .collect::<Result<Vec<_>, _>>()?;
  let mut watch = pc.watch_set(selectors);
  let Some(initial) = watch.recv().await else {
    return Err(RpcError::new(
      codes::INTERNAL,
      "the runner is shutting down",
    ));
  };
  if initial.tasks.is_empty() {
    let named: Vec<String> = targets.iter().map(Target::to_string).collect();
    return Err(RpcError::new(
      codes::NO_MATCH,
      format!("no task matches '{}'", named.join(" ")),
    ));
  }
  Ok((watch, Set::new(initial.tasks)))
}

fn read_tail(store: &LogStore, ids: &[TaskId], params: &LogsParams) -> Tail {
  match params.after_seq {
    Some(after_seq) => {
      store.tail_after(ids, after_seq, params.lines(), params.since())
    }
    None => store.tail(ids, params.lines(), params.since()),
  }
}

/// `logs` without `follow`: the last records, then the lines under way.
pub async fn logs(
  pc: &TaskContext,
  params: LogsParams,
) -> Result<Value, RpcError> {
  let (_, set) = begin(pc, &params).await?;
  let tail = read_tail(pc.logs(), &set.ids, &params);
  let result =
    set.paged_result(&tail, params.lines != Some(0), LOGS_BATCH_BYTES);
  Ok(serde_json::to_value(result).expect("records serialize"))
}

/// `logs` with `follow`.
pub async fn logs_session(
  ctx: &Arc<ServerCtx>,
  conn: SessionConn,
  request_id: u64,
  params: LogsParams,
) {
  let SessionConn {
    mut reg,
    fd,
    hello,
    mut sender,
    mut receiver,
  } = conn;
  let store = ctx.pc.logs().clone();
  // Before the backlog is read, so nothing logged after it goes unseen.
  let mut logged = store.subscribe();
  let (mut watch, mut set) = match begin(&ctx.pc, &params).await {
    Ok(begun) => begun,
    Err(error) => {
      if sender.queue_ctl(CtlMsg::err(request_id, error)).is_ok() {
        finish(
          &mut sender,
          &mut reg.ctl,
          fd,
          Some(&hello),
          receiver.buffered(),
        )
        .await;
      }
      return;
    }
  };
  let tail = read_tail(&store, &set.ids, &params);
  let tasks = set.listed();
  let budget = LOGS_BATCH_BYTES.saturating_sub(json_bytes(&tasks));
  // The lines under way come in the records once they are done.
  let mut pending_records: VecDeque<RpcLogRecord> = tail
    .records
    .iter()
    .map(|record| set.record(record))
    .collect();
  let (first, _) = take_batch(&mut pending_records, budget);
  let backlog = serde_json::to_value(LogsResult {
    tasks,
    records: first,
    more: false,
  })
  .expect("records serialize");
  let mut cursor = tail.cursor;
  if sender.queue_ctl(CtlMsg::ok(request_id, backlog)).is_err() {
    return;
  }

  let stopping = || Bye::new(codes::QUIT, "the runner is stopping");
  let mut frozen = false;
  let mut pending_read = false;
  let bye = 'session: loop {
    if !frozen && sender.pending().is_empty() {
      // Drain any queued set updates before reading so newly matching
      // tasks join the cursor at their `update.seq`.
      loop {
        match watch.try_recv() {
          Ok(update) => {
            if apply_set(&store, &mut set, &mut cursor, update) {
              pending_read = true;
            }
          }
          Err(TryRecvError::Empty) => break,
          Err(TryRecvError::Disconnected) => break 'session Some(stopping()),
        }
      }
      if pending_records.is_empty() && pending_read {
        pending_read = false;
        let items = store.read(&set.ids, &mut cursor);
        pending_records.extend(items.iter().map(|item| set.item(item)));
      }
      if !pending_records.is_empty() {
        let (records, _) = take_batch(&mut pending_records, LOGS_BATCH_BYTES);
        let batch = LogsResult {
          tasks: Vec::new(),
          records,
          more: false,
        };
        if sender.queue_ctl(event(EVENT_LOGS, &batch)).is_err() {
          return;
        }
      }
    }
    tokio::select! {
      tasks = watch.recv(), if !frozen => match tasks {
        Some(update) => {
          if apply_set(&store, &mut set, &mut cursor, update) {
            pending_read = true;
          }
        }
        None => break Some(stopping()),
      },
      // Read once the last batch is written: a client that reads slowly
      // costs nothing, and one left behind hears what it missed.
      changed = logged.changed(),
        if !frozen
          && sender.pending().is_empty()
          && pending_records.is_empty()
          && !pending_read =>
      {
        if changed.is_err() {
          break Some(stopping());
        }
        pending_read = true;
      }
      ctl = reg.ctl.recv() => match ctl {
        Some(ConnCtl::Freeze(reply)) => {
          // The log store doesn't survive an upgrade: the session ends
          // with a bye, which the next image writes, on a connection it
          // takes as a plain one.
          let bye = Bye::new(codes::UPGRADE, "the runner is being upgraded");
          if sender.queue_ctl(CtlMsg::Bye(bye)).is_err() {
            return;
          }
          frozen = true;
          let kind = snap::ConnectionKind::Rpc { pending_upgrade: None };
          let _ = reply.send(carried(
            fd,
            Some(&hello),
            receiver.buffered(),
            &sender,
            kind,
          ));
        }
        // The upgrade failed: the bye is on its way already.
        Some(ConnCtl::Thaw) => break None,
        Some(ConnCtl::Close) | None => break Some(stopping()),
      },
      written = sender.flush(), if !frozen && !sender.pending().is_empty() => {
        if written.is_err() {
          return;
        }
      }
      // Read only to see the client go.
      msg = receiver.recv_ctl(), if !frozen => {
        if msg.is_err() {
          return;
        }
      }
    }
  };
  drop(watch);
  if let Some(bye) = bye
    && sender.queue_ctl(CtlMsg::Bye(bye)).is_err()
  {
    return;
  }
  finish(
    &mut sender,
    &mut reg.ctl,
    fd,
    Some(&hello),
    receiver.buffered(),
  )
  .await;
}

fn apply_set(
  store: &LogStore,
  set: &mut Set,
  cursor: &mut Cursor,
  update: WatchedSet,
) -> bool {
  let next = Set::new(update.tasks);
  let has_unread = store.update_cursor(cursor, &next.ids, update.seq);
  *set = next;
  has_unread
}

/// Counts serialized bytes without allocating.
struct CountWriter(usize);

impl Write for CountWriter {
  fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
    self.0 += buf.len();
    Ok(buf.len())
  }

  fn flush(&mut self) -> std::io::Result<()> {
    Ok(())
  }
}

fn json_bytes<T: Serialize>(value: &T) -> usize {
  let mut w = CountWriter(0);
  let _ = serde_json::to_writer(&mut w, value);
  w.0
}

/// Pops a prefix of `records` whose JSON bytes (plus separating commas)
/// stay within `budget`, always taking at least one record when non-empty.
fn take_batch(
  records: &mut VecDeque<RpcLogRecord>,
  budget: usize,
) -> (Vec<RpcLogRecord>, usize) {
  let mut batch = Vec::new();
  let mut used = 0usize;
  while let Some(front) = records.front() {
    let size = json_bytes(front) + 1;
    if !batch.is_empty() && used + size > budget {
      break;
    }
    used += size;
    batch.push(records.pop_front().expect("checked front"));
  }
  (batch, used)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn take_batch_splits_records_within_budget() {
    let rec = |seq: u64, text: &str| RpcLogRecord {
      seq: Some(seq),
      time_ms: Some(0),
      task: "web".into(),
      kind: RpcLogKind::Line { text: text.into() },
    };
    let single = json_bytes(&rec(1, "aaaaaaaaaa")) + 1;
    let mut queue = VecDeque::from([
      rec(1, "aaaaaaaaaa"),
      rec(2, "bbbbbbbbbb"),
      rec(3, "cccccccccc"),
    ]);
    let (first, _) = take_batch(&mut queue, single * 2);
    assert_eq!(first.len(), 2);
    assert_eq!(queue.len(), 1);
    // Even if a single record exceeds the budget, forward progress holds.
    let (rest, _) = take_batch(&mut queue, 1);
    assert_eq!(rest.len(), 1);
    assert!(queue.is_empty());
  }
}
