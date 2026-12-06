use std::collections::{HashSet, VecDeque};

use indexmap::IndexMap;

use crate::console::action::Action;
use crate::term::key::Key;

/// The bindings of one table: a key sequence to its action. No sequence
/// is the start of another, so a sequence runs as soon as it is typed.
/// No keys at all is `<opener>`: the keys that opened the table.
#[derive(Default)]
struct Bindings {
  by_keys: IndexMap<Vec<Key>, Action>,
}

impl Bindings {
  /// What `keys` run, with `opener` for `<opener>`. The table's own
  /// keys come first, sequences they start too.
  fn get(&self, keys: &[Key], opener: &[Key]) -> Option<&Action> {
    match self.by_keys.get(keys) {
      Some(action) => Some(action),
      None if keys == opener && self.after(keys).next().is_none() => {
        self.by_keys.get(&[][..])
      }
      None => None,
    }
  }

  /// The rest of the opener after `keys`, when `<opener>` is bound and
  /// `keys` start it.
  fn opener_after<'a>(
    &'a self,
    keys: &[Key],
    opener: &'a [Key],
  ) -> Option<(&'a [Key], &'a Action)> {
    let action = self.by_keys.get(&[][..])?;
    let goes_on = opener.len() > keys.len() && opener.starts_with(keys);
    goes_on.then(|| (&opener[keys.len()..], action))
  }

  /// The bindings that go on from `keys`.
  fn after<'a>(
    &'a self,
    keys: &'a [Key],
  ) -> impl Iterator<Item = (&'a [Key], &'a Action)> {
    self
      .by_keys
      .iter()
      .filter(move |(bound, _)| {
        bound.len() > keys.len() && bound.starts_with(keys)
      })
      .map(|(bound, action)| (bound.as_slice(), action))
  }
}

/// Tables of bindings by name. The focus picks one of the groups', and
/// `open-table` any of them for the next binding.
#[derive(Default)]
pub struct Keymap {
  tables: IndexMap<String, Bindings>,
}

/// The tables the focus picks. `Global` holds in every focus, over the
/// focus's own.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeymapGroup {
  Global,
  Tasks,
  Term,
  Copy,
}

impl KeymapGroup {
  pub const ALL: [KeymapGroup; 4] = [
    KeymapGroup::Global,
    KeymapGroup::Tasks,
    KeymapGroup::Term,
    KeymapGroup::Copy,
  ];

  /// The table's name, as `keymap.<name>` in the config.
  pub fn table(self) -> &'static str {
    match self {
      KeymapGroup::Global => "global",
      KeymapGroup::Tasks => "tasks",
      KeymapGroup::Term => "term",
      KeymapGroup::Copy => "term_copy",
    }
  }
}

/// How far typing is into a binding.
#[derive(Default)]
pub struct Pending {
  /// The table `open-table` opened for the next binding, and the keys
  /// that opened it, which `<opener>` matches.
  table: Option<(String, Vec<Key>)>,
  /// The keys typed of a binding that takes more.
  keys: Vec<Key>,
}

impl Pending {
  /// Whether the next key goes on from something.
  pub fn is_active(&self) -> bool {
    self.table.is_some() || !self.keys.is_empty()
  }

  pub fn clear(&mut self) {
    self.table = None;
    self.keys.clear();
  }

  pub fn open(&mut self, table: &str, opener: Vec<Key>) {
    self.table = Some((table.to_string(), opener));
    self.keys.clear();
  }

  /// What `<opener>` matches: nothing unless a table is open.
  pub fn opener(&self) -> &[Key] {
    self.table.as_ref().map_or(&[], |(_, opener)| opener)
  }
}

/// The keys behind an action a binding ran.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ran {
  /// The binding's keys: what an `open-table` in it opens with.
  pub keys: Vec<Key>,
  /// The keys that opened the table the binding is in, which
  /// `send-opener` sends; none for the focus's tables.
  pub opener: Vec<Key>,
}

/// What a key comes to after the keys before it.
pub enum Lookup<'a> {
  Action(&'a Action, Ran),
  /// More keys to come.
  Prefix,
  None,
}

impl Keymap {
  pub fn new() -> Self {
    Self::default()
  }

  pub fn bind(&mut self, table: &str, keys: Vec<Key>, action: Action) {
    let bindings = self.tables.entry(table.to_string()).or_default();
    bindings.by_keys.insert(keys, action);
  }

  pub fn has_table(&self, table: &str) -> bool {
    self.tables.contains_key(table)
  }

  /// The tables the next key is looked up in, the first first: the one
  /// open, or else the global one over the group's.
  fn tables(&self, group: KeymapGroup, pending: &Pending) -> Vec<&Bindings> {
    let names = match &pending.table {
      Some((table, _)) => vec![table.as_str()],
      None => vec![KeymapGroup::Global.table(), group.table()],
    };
    names
      .into_iter()
      .filter_map(|name| self.tables.get(name))
      .collect()
  }

  /// Takes `key` as the one after `pending`. The first table that binds
  /// the keys, or more keys after them, has them; failing all, the key
  /// a US layout has in its place does, so bindings hold on any layout.
  /// The keys typed are kept as they matched. A binding that opens a
  /// table opens it here, with its keys as the opener. A key nothing
  /// goes on with, `<Esc>` for one, drops an open table and keys typed.
  pub fn lookup(
    &self,
    group: KeymapGroup,
    pending: &mut Pending,
    key: &Key,
  ) -> Lookup<'_> {
    let opener = pending.opener().to_vec();
    let tables = self.tables(group, pending);
    for typed in [Some(key.plain()), key.us_layout()].into_iter().flatten() {
      let keys = [pending.keys.as_slice(), &[typed]].concat();
      for bindings in &tables {
        if let Some(action) = bindings.get(&keys, &opener) {
          pending.clear();
          return match action {
            Action::OpenTable { table } if self.has_table(table) => {
              pending.open(table, keys);
              Lookup::Prefix
            }
            action => Lookup::Action(action, Ran { keys, opener }),
          };
        }
        if bindings.after(&keys).next().is_some()
          || bindings.opener_after(&keys, &opener).is_some()
        {
          pending.keys = keys;
          return Lookup::Prefix;
        }
      }
    }
    pending.clear();
    Lookup::None
  }

  /// The fewest keys that run an action from the group, through the
  /// tables they open; of two in a table, the later one. Keys another
  /// table takes first, as `global` takes them from the group's, are
  /// not the action's.
  pub fn keys(&self, group: KeymapGroup, action: &Action) -> Option<Vec<Key>> {
    // A table, the keys that lead to it, and the last of them that
    // opened it.
    let mut queue: VecDeque<(&str, Vec<Key>, &[Key])> = VecDeque::new();
    queue.push_back((KeymapGroup::Global.table(), Vec::new(), &[]));
    queue.push_back((group.table(), Vec::new(), &[]));
    let mut seen = HashSet::new();
    while let Some((table, before, opener)) = queue.pop_front() {
      let Some(bindings) = self.tables.get(table) else {
        continue;
      };
      if !seen.insert(table) {
        continue;
      }
      let found = bindings
        .by_keys
        .iter()
        .rev()
        .filter(|(_, bound)| *bound == action)
        .map(|(keys, _)| if keys.is_empty() { opener } else { keys })
        .map(|keys| [before.as_slice(), keys].concat())
        .find(|keys| self.runs(group, keys, action));
      if found.is_some() {
        return found;
      }
      for (keys, bound) in &bindings.by_keys {
        if let Action::OpenTable { table } = bound {
          let to = [before.as_slice(), keys].concat();
          queue.push_back((table, to, keys));
        }
      }
    }
    None
  }

  /// Whether typing `keys` in the group runs `action`.
  fn runs(&self, group: KeymapGroup, keys: &[Key], action: &Action) -> bool {
    let mut pending = Pending::default();
    for (index, key) in keys.iter().enumerate() {
      match self.lookup(group, &mut pending, key) {
        Lookup::Action(ran, _) => {
          return index + 1 == keys.len() && ran == action;
        }
        Lookup::Prefix => (),
        Lookup::None => return false,
      }
    }
    false
  }

  /// The first keys of bindings that more keys follow: sequences, and
  /// keys that open a table, unless another table takes the key first.
  pub fn prefix_keys(&self, group: KeymapGroup) -> Vec<&Key> {
    let mut keys: Vec<&Key> = Vec::new();
    for bindings in self.tables(group, &Pending::default()) {
      for (bound, action) in bindings.after(&[]) {
        let opens = matches!(action, Action::OpenTable { .. });
        let first = &bound[0];
        if (bound.len() > 1 || opens)
          && !keys.contains(&first)
          && matches!(
            self.lookup(group, &mut Pending::default(), first),
            Lookup::Prefix
          )
        {
          keys.push(first);
        }
      }
    }
    keys
  }

  /// Each key that can follow `pending`, with the action it runs, or
  /// `None` when more keys follow it.
  pub fn next_keys<'a>(
    &'a self,
    group: KeymapGroup,
    pending: &'a Pending,
  ) -> IndexMap<&'a Key, Option<&'a Action>> {
    let typed = pending.keys.as_slice();
    let mut next = IndexMap::new();
    for bindings in self.tables(group, pending) {
      let opener = bindings.opener_after(typed, pending.opener());
      let after = bindings
        .after(typed)
        .map(|(keys, action)| (&keys[typed.len()..], action));
      for (rest, action) in after.chain(opener) {
        let last =
          rest.len() == 1 && !matches!(action, Action::OpenTable { .. });
        next.entry(&rest[0]).or_insert(last.then_some(action));
      }
    }
    next
  }
}

/// Keys as hints show them: `C-a`, `C-a t r`.
pub fn keys_label(keys: &[Key]) -> String {
  use std::fmt::Write;
  let mut label = String::new();
  for key in keys {
    if !label.is_empty() {
      label.push(' ');
    }
    let _ = write!(label, "{key}");
  }
  label
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::term::key::KeyCode;

  fn key(ch: char) -> Key {
    KeyCode::Char(ch).into()
  }

  fn open(table: &str) -> Action {
    Action::OpenTable {
      table: table.to_string(),
    }
  }

  fn keymap() -> Keymap {
    let mut keymap = Keymap::new();
    keymap.bind("global", vec![key('`')], open("leader"));
    keymap.bind("leader", vec![key('z')], Action::Zoom);
    keymap.bind(
      "leader",
      vec![key('t'), key('r')],
      Action::RestartTask { task: None },
    );
    keymap.bind("leader", vec![], Action::SendOpener);
    keymap.bind("leader", vec![key('w')], open("window"));
    keymap.bind("window", vec![key('l')], Action::FocusTerm);
    keymap.bind("tasks", vec![key(' ')], open("leader"));
    keymap.bind("tasks", vec![key('j')], Action::NextTask);
    keymap.bind("tasks", vec![key('J')], Action::MoveTaskDown);
    keymap
  }

  /// Types the keys, giving the action of the last one.
  fn press(
    keymap: &Keymap,
    group: KeymapGroup,
    keys: &[Key],
  ) -> Option<Action> {
    let mut pending = Pending::default();
    let mut action = None;
    for key in keys {
      action = match keymap.lookup(group, &mut pending, key) {
        Lookup::Action(action, _) => Some(action.clone()),
        Lookup::Prefix | Lookup::None => None,
      };
    }
    action
  }

  #[test]
  fn an_open_table_takes_the_next_binding_in_every_group() {
    let keymap = keymap();
    for group in [KeymapGroup::Tasks, KeymapGroup::Term, KeymapGroup::Copy] {
      assert_eq!(
        press(&keymap, group, &[key('`'), key('z')]),
        Some(Action::Zoom)
      );
      assert_eq!(
        press(&keymap, group, &[key('`'), key('t'), key('r')]),
        Some(Action::RestartTask { task: None })
      );
      assert_eq!(
        press(&keymap, group, &[key('`'), key('w'), key('l')]),
        Some(Action::FocusTerm)
      );
    }
    assert_eq!(press(&keymap, KeymapGroup::Term, &[key('j')]), None);
    // The group's keys are not the table's.
    assert_eq!(
      press(&keymap, KeymapGroup::Tasks, &[key('`'), key('j')]),
      None
    );
  }

  #[test]
  fn the_opener_is_the_keys_that_opened_the_table() {
    let keymap = keymap();
    let mut pending = Pending::default();
    let group = KeymapGroup::Term;
    for (typed, opener) in [('`', vec![key('`')]), ('w', vec![key('w')])] {
      assert!(matches!(
        keymap.lookup(group, &mut pending, &key(typed)),
        Lookup::Prefix
      ));
      assert_eq!(pending.opener(), opener);
    }
    // It goes with the binding the table ran, and the table with it.
    let Lookup::Action(action, ran) =
      keymap.lookup(group, &mut pending, &key('l'))
    else {
      panic!("no action");
    };
    assert_eq!(action, &Action::FocusTerm);
    assert_eq!(
      ran,
      Ran {
        keys: vec![key('l')],
        opener: vec![key('w')]
      }
    );
    assert!(!pending.is_active());
    assert!(pending.opener().is_empty());
    // A binding of the focus's tables has none.
    let Lookup::Action(_, ran) =
      keymap.lookup(KeymapGroup::Tasks, &mut Pending::default(), &key('j'))
    else {
      panic!("no action");
    };
    assert_eq!(ran.opener, []);
  }

  #[test]
  fn a_key_no_binding_goes_on_with_ends_the_sequence() {
    let keymap = keymap();
    let mut pending = Pending::default();
    let group = KeymapGroup::Tasks;
    assert!(matches!(
      keymap.lookup(group, &mut pending, &key('`')),
      Lookup::Prefix
    ));
    assert!(pending.is_active());
    assert!(matches!(
      keymap.lookup(group, &mut pending, &key('j')),
      Lookup::None
    ));
    assert!(!pending.is_active());
    // And the next key starts over.
    assert!(matches!(
      keymap.lookup(group, &mut pending, &key('j')),
      Lookup::Action(Action::NextTask, _)
    ));
  }

  #[test]
  fn keys_go_through_the_tables_that_lead_to_an_action() {
    let keymap = keymap();
    let label =
      |action| keys_label(&keymap.keys(KeymapGroup::Tasks, &action).unwrap());
    assert_eq!(label(Action::NextTask), "j");
    assert_eq!(label(Action::RestartTask { task: None }), "` t r");
    assert_eq!(label(Action::FocusTerm), "` w l");
    assert!(keymap.keys(KeymapGroup::Tasks, &Action::Quit).is_none());

    let mut pending = Pending::default();
    keymap.lookup(KeymapGroup::Term, &mut pending, &key('`'));
    let next = keymap.next_keys(KeymapGroup::Term, &pending);
    let next: Vec<_> = next.into_iter().collect();
    assert_eq!(
      next,
      [
        (&key('z'), Some(&Action::Zoom)),
        (&key('t'), None),
        (&key('w'), None),
        (&key('`'), Some(&Action::SendOpener)),
      ]
    );
    assert_eq!(keymap.prefix_keys(KeymapGroup::Term), [&key('`')]);
    let sent = keymap.keys(KeymapGroup::Term, &Action::SendOpener);
    assert_eq!(keys_label(&sent.unwrap()), "` `");
  }

  #[test]
  fn opener_is_whatever_keys_opened_the_table() {
    let mut keymap = keymap();
    let tasks = KeymapGroup::Tasks;
    let sent = Some(Action::SendOpener);
    assert_eq!(press(&keymap, tasks, &[key('`'), key('`')]), sent);
    assert_eq!(press(&keymap, tasks, &[key(' '), key(' ')]), sent);
    // Not the other one's.
    assert_eq!(press(&keymap, tasks, &[key(' '), key('`')]), None);
    // Nothing is the opener of the focus's own tables.
    assert_eq!(
      press(&keymap, tasks, &[key('j'), key('j')]),
      Some(Action::NextTask)
    );

    // An opener of two keys takes both.
    keymap.bind("global", vec![key('`')], Action::Zoom);
    keymap.bind("global", vec![key('g'), key('w')], open("leader"));
    let mut pending = Pending::default();
    for typed in ['g', 'w', 'g'] {
      assert!(matches!(
        keymap.lookup(tasks, &mut pending, &key(typed)),
        Lookup::Prefix
      ));
    }
    let next: Vec<_> = keymap.next_keys(tasks, &pending).into_iter().collect();
    assert_eq!(next, [(&key('w'), Some(&Action::SendOpener))]);
    assert!(matches!(
      keymap.lookup(tasks, &mut pending, &key('w')),
      Lookup::Action(Action::SendOpener, _)
    ));
  }

  #[test]
  fn the_tables_own_keys_come_before_the_opener() {
    let mut keymap = keymap();
    keymap.bind("leader", vec![key(' '), key('x')], Action::Quit);
    let tasks = KeymapGroup::Tasks;
    assert_eq!(press(&keymap, tasks, &[key(' '), key(' ')]), None);
    assert_eq!(
      press(&keymap, tasks, &[key(' '), key(' '), key('x')]),
      Some(Action::Quit)
    );
    // A key past the opener's length that nothing binds ends it all.
    assert_eq!(press(&keymap, tasks, &[key('`'), key('t'), key('x')]), None);
    keymap.bind("leader", vec![key('`')], Action::Zoom);
    assert_eq!(
      press(&keymap, tasks, &[key('`'), key('`')]),
      Some(Action::Zoom)
    );
  }

  #[test]
  fn esc_drops_a_table_and_keys_typed_unless_bound() {
    let mut keymap = keymap();
    keymap.bind("leader", vec![KeyCode::Esc.into()], Action::Quit);
    keymap.bind("tasks", vec![KeyCode::Esc.into()], Action::Zoom);
    let esc = Key::from(KeyCode::Esc);
    let tasks = KeymapGroup::Tasks;
    // A table that binds it runs its binding.
    assert_eq!(
      press(&keymap, tasks, &[key('`'), esc.clone()]),
      Some(Action::Quit)
    );
    // Where nothing goes on with it, it drops what was typed.
    for typed in [vec![key('`'), key('t')], vec![key('`'), key('w')]] {
      let mut pending = Pending::default();
      for key in &typed {
        keymap.lookup(tasks, &mut pending, key);
      }
      assert!(pending.is_active());
      assert!(!keymap.next_keys(tasks, &pending).contains_key(&esc));
      assert!(matches!(
        keymap.lookup(tasks, &mut pending, &esc),
        Lookup::None
      ));
      assert!(!pending.is_active(), "{typed:?}");
    }
    // With nothing typed, the focus's binding has it.
    assert_eq!(press(&keymap, tasks, &[esc]), Some(Action::Zoom));
  }
}
