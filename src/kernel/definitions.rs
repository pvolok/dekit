//! What the tasks are made from: each one's definition, the next one for
//! a task redefined since its run started, and the config entry it comes
//! from.

use std::collections::HashMap;

use super::kernel_message::{
  DuplicateRequest, MakeCopy, RegisterError, TaskUpdate,
};
use super::task::TaskId;
use crate::spec::field::Field;
use crate::spec::layer::Deps;
use crate::spec::{Def, Source};

pub struct Definition {
  /// What its current or last run started from.
  run: Def,
  /// What the next one starts from, when it was redefined since.
  next: Option<Def>,
  /// The config entry it is written in: what it has otherwise was changed
  /// here. None for the runner's own.
  pub origin: Option<Source>,
  /// Makes a copy of the task.
  pub make_copy: Option<MakeCopy>,
}

impl Definition {
  /// As it is now: what the next run starts from.
  pub fn now(&self) -> &Def {
    self.next.as_ref().unwrap_or(&self.run)
  }

  /// What the run under way started from, when the task was redefined
  /// since.
  pub fn outdated_run(&self) -> Option<&Def> {
    self.next.as_ref().map(|_| &self.run)
  }

  fn both(&mut self) -> impl Iterator<Item = &mut Def> {
    std::iter::once(&mut self.run).chain(self.next.as_mut())
  }

  /// What an update makes of it, or why it is refused.
  pub fn updated(&self, update: &TaskUpdate) -> Result<Def, RegisterError> {
    let now = self.now();
    if update.was.as_ref().is_some_and(|was| was != now.here()) {
      return Err(RegisterError::Changed);
    }
    Def::new(now.base().clone(), update.here.clone()).map_err(invalid)
  }

  /// What a copy of it is made from.
  pub fn copied(&self, req: &DuplicateRequest) -> Result<Def, RegisterError> {
    let now = self.now();
    let here = match &req.here {
      Some(here) => here.clone(),
      None => now.labeled(req.label.clone()),
    };
    let copy = Def::new(now.base().clone(), here).map_err(invalid)?;
    let log = req.here.as_ref().and_then(|here| here.log.value());
    if log.is_some_and(|log| log.file.value().is_some()) {
      return Ok(copy);
    }
    Def::new(copy.base().clone(), copy.for_copy()).map_err(invalid)
  }
}

/// A definition's, with deps named by where the tasks are now.
pub struct Renamed {
  run: Def,
  next: Option<Def>,
}

impl Renamed {
  /// As `Definition::now`.
  pub fn now(&self) -> &Def {
    self.next.as_ref().unwrap_or(&self.run)
  }
}

pub fn invalid(err: anyhow::Error) -> RegisterError {
  RegisterError::Invalid(format!("{err:#}"))
}

/// The definitions of the tasks made from one; the others have none.
#[derive(Default)]
pub struct Definitions {
  tasks: HashMap<TaskId, Definition>,
}

impl Definitions {
  pub fn insert(
    &mut self,
    id: TaskId,
    run: Def,
    next: Option<Def>,
    origin: Option<Source>,
    make_copy: Option<MakeCopy>,
  ) {
    let definition = Definition {
      run,
      next,
      origin,
      make_copy,
    };
    self.tasks.insert(id, definition);
  }

  pub fn remove(&mut self, id: TaskId) {
    self.tasks.remove(&id);
  }

  pub fn get(&self, id: TaskId) -> Option<&Definition> {
    self.tasks.get(&id)
  }

  pub fn iter(&self) -> impl Iterator<Item = (TaskId, &Definition)> {
    self.tasks.iter().map(|(id, definition)| (*id, definition))
  }

  /// A run starts, from the definition as it is now. Returns that, and
  /// whether it is another than the last run's.
  pub fn start(&mut self, id: TaskId) -> Option<(&Def, bool)> {
    let definition = self.tasks.get_mut(&id)?;
    let next = definition.next.take();
    let redefined = next.is_some();
    if let Some(next) = next {
      definition.run = next;
    }
    Some((&definition.run, redefined))
  }

  /// Redefines a task; with `origin`, it comes from there from now on.
  /// Unless it is `idle`, its run, under way or ended, stays as it
  /// started.
  pub fn set(
    &mut self,
    id: TaskId,
    def: Def,
    origin: Option<Source>,
    idle: bool,
  ) {
    let Some(definition) = self.tasks.get_mut(&id) else {
      return;
    };
    if origin.is_some() {
      definition.origin = origin;
    }
    if definition.now().spec() == def.spec() {
      // It runs the same, whoever says so now.
      *definition.next.as_mut().unwrap_or(&mut definition.run) = def;
    } else if idle {
      definition.run = def;
      definition.next = None;
    } else {
      definition.next = Some(def);
    }
  }

  pub fn set_label(&mut self, id: TaskId, label: &Option<String>) {
    let Some(definition) = self.tasks.get_mut(&id) else {
      return;
    };
    for def in definition.both() {
      let here = def.labeled(label.clone());
      if let Ok(labeled) = Def::new(def.base().clone(), here) {
        *def = labeled;
      }
    }
  }

  /// The tasks with deps that name a moved one, each with these as they
  /// will be.
  pub fn renamed(
    &self,
    moved: &HashMap<String, String>,
  ) -> Vec<(TaskId, Renamed)> {
    let names = |def: &Def| {
      let mut deps = def.base().deps().iter().chain(def.here().deps());
      deps.any(|dep| moved.contains_key(dep))
    };
    let rename = |def: &Def| match names(def) {
      true => def.rename_deps(moved).unwrap_or_else(|_| def.clone()),
      false => def.clone(),
    };
    let renamed = |(id, definition): (&TaskId, &Definition)| {
      let Definition { run, next, .. } = definition;
      let any = names(run) || next.as_ref().is_some_and(names);
      any.then(|| {
        let (run, next) = (rename(run), next.as_ref().map(rename));
        (*id, Renamed { run, next })
      })
    };
    self.tasks.iter().filter_map(renamed).collect()
  }

  pub fn set_renamed(&mut self, id: TaskId, renamed: Renamed) {
    if let Some(definition) = self.tasks.get_mut(&id) {
      definition.run = renamed.run;
      definition.next = renamed.next;
    }
  }

  /// Takes deps from a task as if that was changed here, for its next run.
  pub fn drop_dep(&mut self, id: TaskId, dep: impl Fn(&str) -> bool) {
    let Some(definition) = self.tasks.get_mut(&id) else {
      return;
    };
    let now = definition.now();
    let deps = now.flat().deps().iter().filter(|name| !dep(name)).cloned();
    let mut here = now.here().clone();
    here.deps = Field::Set(Deps::new(deps.collect()));
    if let Ok(def) = Def::new(now.base().clone(), here) {
      *definition.next.as_mut().unwrap_or(&mut definition.run) = def;
    }
  }
}
