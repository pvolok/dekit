//! Property: what a listener hears, applied in order, is the list. Random
//! registrations, moves, removals, and renames over a few paths; after
//! each step the list replayed from the notices is the one the tree has.

use proptest::prelude::*;

use super::Kernel;
use crate::kernel::kernel_message::{
  FolderDef, FolderSettings, Heard, KernelCommand, KernelMessage, MoveTask,
  Now, Place, Registration, Reload, SpaceSelector, TaskRegistration,
  TaskSelector,
};
use crate::kernel::task::{
  INIT_TASK_ID, TargetTask, TaskDef, TaskId, TaskNotify,
};
use crate::kernel::task_key::{TaskKey, TaskSpaceId};
use crate::kernel::task_path::TaskPath;

const PATHS: [&str; 12] = [
  "a", "b", "c", "g", "g/a", "g/b", "h/a", "h/g/a", "g/h/b", "h", "g/h", "h/b",
];

#[derive(Clone, Debug)]
enum Kind {
  /// With deps, there or not.
  Task(Vec<TaskPath>),
  Folder,
}

#[derive(Clone, Debug)]
enum Op {
  /// One, at a place; or several in one batch.
  Register(Vec<(Kind, TaskPath, Place)>),
  Move(TaskPath, TaskPath, Place),
  Remove(TaskPath),
  /// Takes away the folder or task there, and registers the batch.
  Reload(TaskPath, Vec<(Kind, TaskPath, Place)>),
  SetFolder(TaskPath, bool),
  Label(TaskPath),
}

fn path() -> impl Strategy<Value = TaskPath> {
  prop::sample::select(PATHS.as_slice())
    .prop_map(|path| TaskPath::new(path).unwrap())
}

fn place() -> impl Strategy<Value = Place> {
  prop_oneof![
    Just(Place::Keep),
    Just(Place::First),
    Just(Place::Last),
    path().prop_map(Place::After),
  ]
}

fn batch() -> impl Strategy<Value = Vec<(Kind, TaskPath, Place)>> {
  let deps = prop::collection::vec(path(), 0..3);
  let kind = prop_oneof![deps.prop_map(Kind::Task), Just(Kind::Folder)];
  prop::collection::vec((kind, path(), place()), 1..5)
}

fn op() -> impl Strategy<Value = Op> {
  prop_oneof![
    5 => batch().prop_map(Op::Register),
    5 => (path(), path(), place()).prop_map(|(a, b, at)| Op::Move(a, b, at)),
    1 => path().prop_map(Op::Remove),
    2 => (path(), batch()).prop_map(|(gone, new)| Op::Reload(gone, new)),
    1 => (path(), any::<bool>()).prop_map(|(p, c)| Op::SetFolder(p, c)),
    1 => path().prop_map(Op::Label),
  ]
}

fn registration(
  id: TaskId,
  kind: Kind,
  path: TaskPath,
  place: Place,
) -> Registration {
  match kind {
    Kind::Folder => Registration::Folder(FolderDef {
      id,
      space: TaskSpaceId::default_space(),
      path,
      place,
      settings: Default::default(),
    }),
    Kind::Task(deps) => {
      let deps: Vec<_> = deps.iter().map(|dep| format!("{dep}")).collect();
      let yaml = format!("{{cmd: [x], deps: [{}]}}", deps.join(", "));
      let registration = TaskRegistration {
        task_id: id,
        def: TaskDef {
          path: Some(path),
          place,
          def: Some(crate::test_util::def(&yaml)),
          ..TaskDef::default()
        },
        factory: Box::new(|_| Box::new(TargetTask)),
      };
      registration.into()
    }
  }
}

/// How a task or folder is, as listeners are told.
fn shown(now: &Now) -> String {
  match now {
    Now::Task(now) => {
      let deps = now.def.as_ref().map(|def| def.flat().deps().to_vec());
      format!("{:?} {:?} {deps:?}", now.info.path, now.info.label)
    }
    Now::Folder(now) => format!("{:?} {:?}", now.path, now.settings),
  }
}

/// A listener's copy of the list, kept from what it hears: each notice
/// says how the task or folder is, and what it is listed after.
#[derive(Default)]
struct Replayed(Vec<(TaskId, String)>);

impl Replayed {
  fn hear(&mut self, heard: Heard) {
    let Heard::Notify {
      from,
      notify,
      now,
      after,
    } = heard
    else {
      return;
    };
    let was = self.0.len();
    self.0.retain(|(id, _)| *id != from);
    let known = self.0.len() < was;
    assert_eq!(known, !matches!(notify, TaskNotify::Added), "{notify:?}");
    let Some(now) = now else {
      assert!(matches!(notify, TaskNotify::Removed), "{notify:?}");
      return;
    };
    let at = after.map_or(0, |after| {
      let before = self.0.iter().position(|(id, _)| *id == after);
      before.expect("listed after one heard of before") + 1
    });
    self.0.insert(at, (from, shown(&now)));
  }
}

fn run_case(ops: Vec<Op>) {
  let mut kernel = Kernel::new();
  let root = TaskKey::default_space(TaskPath::root());
  let (tx, mut heard) = tokio::sync::mpsc::unbounded_channel();
  let turn = |kernel: &mut Kernel, command| {
    kernel.dispatch(KernelMessage {
      from: INIT_TASK_ID,
      command,
    });
    kernel.graph.settle();
    kernel.graph.tell_settled();
  };
  let listen = KernelCommand::Listen(root.clone(), tx);
  turn(&mut kernel, listen);

  let mut replayed = Replayed::default();
  for (step, op) in ops.into_iter().enumerate() {
    let said = format!("{op:?}");
    let at = |path: &TaskPath| {
      TaskSelector::Glob(SpaceSelector::default_space(), path.to_string())
    };
    let folders = kernel.graph.tree().folders(&SpaceSelector::default_space());
    let folder = |path: &TaskPath| {
      let folder = folders.iter().find(|folder| folder.path == *path);
      folder.map_or(TaskId(0), |folder| folder.id)
    };
    let command = match op {
      Op::Register(batch) => {
        let batch = batch.into_iter().map(|(kind, path, place)| {
          registration(kernel.graph.alloc_id(), kind, path, place)
        });
        let (ack, _) = tokio::sync::oneshot::channel();
        KernelCommand::RegisterTasks(batch.collect(), ack)
      }
      Op::Move(from, to, place) => {
        let (reply, _) = tokio::sync::oneshot::channel();
        let space = TaskSpaceId::default_space();
        let req = MoveTask {
          space,
          from,
          to,
          place,
        };
        KernelCommand::Move(req, reply)
      }
      Op::Remove(path) => KernelCommand::Remove(at(&path), None),
      Op::Reload(gone, batch) => {
        let key = TaskKey::default_space(gone.clone());
        let gone = kernel.graph.tree().at(&key).unwrap_or(folder(&gone));
        let batch = batch.into_iter().map(|(kind, path, place)| {
          registration(kernel.graph.alloc_id(), kind, path, place)
        });
        let reload = Reload {
          removed: vec![gone],
          added: batch.collect(),
          rebased: Vec::new(),
        };
        let (reply, _) = tokio::sync::oneshot::channel();
        KernelCommand::Reload(Box::new(reload), reply)
      }
      Op::SetFolder(path, collapsed) => {
        let settings = FolderSettings {
          collapsed,
          origin: None,
        };
        KernelCommand::SetFolder(folder(&path), settings, None)
      }
      Op::Label(path) => {
        KernelCommand::SetLabel(at(&path), Some(format!("l{step}")), None)
      }
    };
    turn(&mut kernel, command);
    while let Ok(heard) = heard.try_recv() {
      replayed.hear(heard);
    }

    let graph = &kernel.graph;
    graph.check_deps();
    let listed = graph.tree().at_or_under(&root).into_iter();
    let list: Vec<(TaskId, String)> = listed
      .map(|id| {
        let task = graph.describe(id).map(|task| Now::Task(Box::new(task)));
        let folder = || Now::Folder(Box::new(graph.tree().folder(id).unwrap()));
        (id, shown(&task.unwrap_or_else(folder)))
      })
      .collect();
    assert_eq!(replayed.0, list, "after {said}");
  }
}

proptest! {
  #![proptest_config(ProptestConfig::with_cases(512))]
  #[test]
  fn what_a_listener_hears_is_the_list(
    ops in prop::collection::vec(op(), 1..25)
  ) {
    run_case(ops);
  }
}
