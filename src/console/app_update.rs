//! The console's part in updating dekit: carrying out the update
//! dialog's steps, showing a runner again that was started again, and
//! going on in the new dekit.

use crate::binary;
use crate::console::{
  host::Ended,
  link::{Link, is_code, socket_connector},
  modal::update::{How, Refusal, Switch, UpdateEvent, UpdateModal, UpdateStep},
  reopen::{Reopen, View},
};
use crate::dekit::update;
use crate::protocol::codes;
use crate::runner::RunnerSpec;

use super::App;

impl App {
  pub(super) fn show_update(&mut self) {
    // `dekit mprocs` has its tasks in this very process.
    if !self.has_project() {
      return;
    }
    self.open(Box::new(UpdateModal::new()));
    self.update_modal = self.modal_seq;
    let seq = self.modal_seq;
    self.spawn(async move {
      let found = update::find().await.map_err(|err| format!("{err:#}"));
      move |app: &mut App| app.tell_update(seq, UpdateEvent::Found(found))
    });
  }

  /// Tells the update dialog, or once it was closed the user, of an
  /// error.
  fn tell_update(&mut self, seq: u64, event: UpdateEvent) {
    if let Some(modal) = self.modal_at(seq) {
      let result = modal.update(event);
      self.modal_result(result);
    } else if let Some(error) = event.error() {
      self.toast(error, true);
    }
  }

  /// Carries out what the update dialog asked for, and tells it how that
  /// went. Closing the dialog ends the update after this step.
  pub(super) fn update_step(&mut self, step: UpdateStep) {
    let seq = self.modal_seq;
    match step {
      UpdateStep::Install { version } => self.spawn(async move {
        let installed = update::install(&version).await;
        let installed = installed.map_err(|err| format!("{err:#}"));
        move |app: &mut App| {
          app.tell_update(seq, UpdateEvent::Installed(installed))
        }
      }),
      UpdateStep::Switch(switches) => {
        for switch in switches {
          self.updating += 1;
          self.spawn(async move {
            let result = carry_out(&switch).await;
            // The runner started again is another one, to be followed anew.
            let link = match (&result, switch.how) {
              (Ok(()), How::Restart) => Some(link(&switch.runner).await),
              _ => None,
            };
            move |app: &mut App| app.runner_updated(seq, switch, result, link)
          });
        }
      }
      UpdateStep::Reopen { toast } => self.reopen(seq, toast),
    }
  }

  /// A runner is done being switched, restarted or stopped.
  fn runner_updated(
    &mut self,
    seq: u64,
    Switch { runner, how, .. }: Switch,
    result: Result<(), Refusal>,
    link: Option<anyhow::Result<Link>>,
  ) {
    self.updating -= 1;
    self.failed.remove(&runner);
    if let Some(id) = self.shown(&runner) {
      match (&result, link) {
        (_, Some(Ok(link))) => self.relink(id, link),
        (_, Some(Err(err))) => self.explain_lost(id, format!("{err:#}")),
        (Err(refusal), None) => self.explain_lost(id, refusal.why.clone()),
        (Ok(()), None) if how == How::Stop => self.drop_runner(id),
        (Ok(()), None) => (),
      }
    }
    self.tell_update(seq, UpdateEvent::Switched { runner, result });
  }

  /// Whether an update is on, so that a runner that is gone can come back.
  pub(super) fn is_updating(&self) -> bool {
    self.updating > 0
      || (self.modal.is_some() && self.modal_seq == self.update_modal)
  }

  /// The runner and the path to go on with: those shown, or if that
  /// runner was left stopped, another runner if there is one.
  fn to_reopen(&self) -> Option<(RunnerSpec, Option<String>)> {
    let focused = self.focused()?;
    if focused.lost.is_some()
      && let Some(other) = self.runners.iter().find(|r| r.lost.is_none())
    {
      return Some((other.link.runner().cloned()?, None));
    }
    Some((focused.link.runner().cloned()?, self.selected_remote()))
  }

  /// Goes on in the dekit now at this one's path, if it runs, in place of
  /// this console.
  fn reopen(&self, seq: u64, toast: String) {
    self.spawn(async move {
      let held = async { binary::on_disk(&binary::this()?.path).await };
      let held = held.await;
      move |app: &mut App| {
        if app.modal_at(seq).is_none() {
          return;
        }
        if let Err(err) = held {
          let why = format!("{err:#}");
          return app.tell_update(seq, UpdateEvent::NotReopened(why));
        }
        let Some((runner, select)) = app.to_reopen() else {
          // Every runner was stopped: `let_go` leaves.
          app.modal = None;
          return;
        };
        let view = View {
          all_projects: app.state.tab().project.is_none(),
          select,
          toast: Some(toast),
        };
        app.exit(Ended::Reopen(Reopen { runner, view }));
      }
    });
  }
}

async fn link(runner: &RunnerSpec) -> anyhow::Result<Link> {
  Link::open(Some(runner.clone()), socket_connector(runner.clone())).await
}

async fn carry_out(switch: &Switch) -> Result<(), Refusal> {
  let Switch {
    runner,
    binary,
    how,
  } = switch;
  let done = match how {
    How::Live => update::switch_runner(runner, binary).await.map(drop),
    How::Restart => update::restart_runner(runner, binary).await,
    How::Stop => update::stop_runner(runner, binary).await,
  };
  done.map_err(|err| Refusal {
    why: format!("{err:#}"),
    offer: if is_code(&err, codes::BUSY) {
      // Another dekit is at it: not one to stop.
      None
    } else if runner.root.is_dir() {
      Some(How::Restart)
    } else {
      Some(How::Stop)
    },
  })
}
