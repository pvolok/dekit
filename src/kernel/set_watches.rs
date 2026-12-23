//! The watched sets (`KernelCommand::WatchSet`): which tasks some
//! selectors match, sent again whenever that changes.

use tokio::sync::mpsc::UnboundedSender;

use super::graph::Graph;
use super::kernel_message::{SetTask, TaskSelector, WatchedSet};

struct SetWatch {
  selectors: Vec<TaskSelector>,
  sender: UnboundedSender<WatchedSet>,
  /// As last sent.
  last: Vec<SetTask>,
}

#[derive(Default)]
pub struct SetWatches(Vec<SetWatch>);

impl SetWatches {
  pub fn begin(
    &mut self,
    graph: &Graph,
    selectors: Vec<TaskSelector>,
    sender: UnboundedSender<WatchedSet>,
  ) {
    // A watch whose receiver is gone goes now: without a change, `check`
    // would not get to it.
    self.0.retain(|watch| !watch.sender.is_closed());
    let last = graph.set_of(&selectors);
    let tasks = last.clone();
    let seq = graph.logs().seq();
    if sender.send(WatchedSet { tasks, seq }).is_ok() {
      self.0.push(SetWatch {
        selectors,
        sender,
        last,
      });
    }
  }

  /// To be called when the graph changed; `seq` is the log store's before
  /// the step that did it.
  pub fn check(&mut self, graph: &Graph, seq: u64) {
    self.0.retain_mut(|watch| {
      let tasks = graph.set_of(&watch.selectors);
      if tasks == watch.last {
        return !watch.sender.is_closed();
      }
      watch.last = tasks.clone();
      watch.sender.send(WatchedSet { tasks, seq }).is_ok()
    });
  }
}
