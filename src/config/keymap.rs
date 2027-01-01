use anyhow::{Result, bail};
use indexmap::IndexMap;

use crate::cfg::{CfgNode, CfgObj};
use crate::console::action::{Action, CopyMove, FoldOp, RunnerTab, ScrollUnit};
use crate::console::keymap::{Keymap, KeymapGroup};
#[cfg(test)]
use crate::term::key::KeyMods;
use crate::term::key::{Key, KeyCode};

/// The table `<C-a>` opens by default.
const LEADER: &str = "leader";
const OPENER: &str = "<opener>";

/// The keys of a binding, typed one after another, in vim notation:
/// `gg`, `<C-w>v`. A character is its own key and `<...>` names one.
/// `<opener>`, alone, is whatever keys opened the table, and has no
/// keys of its own.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct KeySeq(Vec<Key>);

impl KeySeq {
  pub fn parse(text: &str) -> Result<KeySeq> {
    if text.eq_ignore_ascii_case(OPENER) {
      return Ok(KeySeq(Vec::new()));
    }
    // A key's name without its `<>` would be its letters one by one.
    if !text.starts_with('<')
      && text.chars().count() > 1
      && Key::parse(&format!("<{text}>")).is_ok()
    {
      bail!("'{text}' is not a key: write '<{text}>'");
    }
    let mut keys = Vec::new();
    let mut rest = text;
    while let Some(ch) = rest.chars().next() {
      // A `<` that no `>` closes is the character.
      let len = match rest.find('>') {
        Some(close) if ch == '<' => close + 1,
        _ => ch.len_utf8(),
      };
      let (spec, tail) = rest.split_at(len);
      if spec.eq_ignore_ascii_case(OPENER) {
        bail!("'{OPENER}' is a binding's keys alone, not part of them");
      }
      keys.push(if spec.starts_with('<') && len > 1 {
        Key::parse(spec)?
      } else {
        KeyCode::Char(ch).into()
      });
      rest = tail;
    }
    if keys.is_empty() {
      bail!("Expected a key");
    }
    Ok(KeySeq(keys))
  }

  /// Whether one is the other or starts it. Nothing times a sequence
  /// out, so a table can bind only one of the two. The opener is keys
  /// only once a table is open, and gives way to the table's own.
  fn overlaps(&self, other: &KeySeq) -> bool {
    if self.0.is_empty() || other.0.is_empty() {
      return false;
    }
    let len = self.0.len().min(other.0.len());
    self.0[..len] == other.0[..len]
  }
}

impl From<Key> for KeySeq {
  fn from(key: Key) -> Self {
    KeySeq(vec![key])
  }
}

type Bindings = IndexMap<KeySeq, Action>;

/// The tables of bindings by name: the groups' and any the config adds
/// for `open-table`.
#[derive(Clone, Debug)]
pub struct KeymapConfig {
  tables: IndexMap<String, Bindings>,
}

impl Default for KeymapConfig {
  fn default() -> Self {
    let mut keymap = Self::base();
    let open = Action::OpenTable {
      table: LEADER.to_string(),
    };
    keymap.bind(KeymapGroup::Global.table(), "<C-a>", open);
    keymap.bind(KeymapGroup::Tasks.table(), "U", Action::ShowUpdate);
    keymap.bind(KeymapGroup::Tasks.table(), "A", Action::ToggleAllProjects);
    keymap.add_leader_defaults();
    keymap
  }
}

impl KeymapConfig {
  /// The bindings mprocs has: no tables but the groups', and `<C-a>`
  /// toggles the focus.
  pub fn classic() -> Self {
    let mut keymap = Self::base();
    for group in [KeymapGroup::Tasks, KeymapGroup::Term, KeymapGroup::Copy] {
      keymap.bind(group.table(), "<C-a>", Action::ToggleFocus);
    }
    keymap
  }

  fn base() -> Self {
    let mut keymap = Self {
      tables: IndexMap::new(),
    };
    keymap.add_defaults();
    keymap
  }

  /// Takes the file's `keymap`, giving what there is to warn of.
  pub fn merge(&mut self, obj: &CfgObj<'_>) -> Result<Vec<String>> {
    let mut warnings = Vec::new();
    let Some(node) = obj.get("keymap") else {
      return Ok(warnings);
    };
    let keymap = node.as_obj()?;
    // All of it or none: an error leaves the keymap as it was.
    let mut tables = self.tables.clone();
    for (name, table) in keymap.iter() {
      let bindings = tables.entry(name.to_string()).or_default();
      add_keys(bindings, &table, &mut warnings)?;
    }
    self.tables = tables;
    // A table nothing opens is most likely a name spelled wrong.
    let mut opened = Vec::new();
    for action in self.tables.values().flat_map(|bindings| bindings.values()) {
      tables_opened(action, &mut opened);
    }
    for (name, _) in keymap.iter() {
      let group = KeymapGroup::ALL.iter().any(|group| group.table() == name);
      if !group && !opened.contains(&name) {
        let unused = format!("no binding opens the table '{name}'");
        warnings.push(node.error(unused).to_string());
      }
    }
    for table in opened {
      if !self.tables.contains_key(table) {
        let missing = format!("open-table names no table '{table}'");
        warnings.push(node.error(missing).to_string());
      }
    }
    Ok(warnings)
  }

  fn table_mut(&mut self, table: &str) -> &mut Bindings {
    self.tables.entry(table.to_string()).or_default()
  }

  pub fn group_mut(&mut self, group: KeymapGroup) -> &mut Bindings {
    self.table_mut(group.table())
  }

  fn bind(&mut self, table: &str, keys: &str, action: Action) {
    let keys = KeySeq::parse(keys).expect("the keys of a default binding");
    self.table_mut(table).insert(keys, action);
  }

  fn add_defaults(&mut self) {
    let [tasks, copy] = [KeymapGroup::Tasks.table(), KeymapGroup::Copy.table()];

    let scroll_up = |n, unit| Action::ScrollUp { n, unit };
    let scroll_down = |n, unit| Action::ScrollDown { n, unit };
    let fold = |op| Action::Fold {
      op,
      target: Some("**".to_string()),
    };
    let ctrl_c = Key::parse("<C-c>").expect("a key");

    // Of two keys for an action, hints show the later one.
    for (keys, action) in [
      ("q", Action::ShowQuit),
      ("Q", Action::Down),
      ("p", Action::ShowCommandsMenu),
      (
        "P",
        Action::ShowRunnerSelect {
          tab: RunnerTab::Switch,
        },
      ),
      ("<Down>", Action::NextTask),
      ("j", Action::NextTask),
      ("<Up>", Action::PrevTask),
      ("k", Action::PrevTask),
      ("<Left>", Action::Collapse),
      ("h", Action::Collapse),
      ("<Right>", Action::Expand),
      ("l", Action::Expand),
      ("H", fold(FoldOp::Close)),
      ("L", fold(FoldOp::Open)),
      ("s", Action::StartTask { task: None }),
      ("x", Action::StopTask { task: None }),
      ("X", Action::KillTask { task: None }),
      ("r", Action::RestartTask { task: None }),
      ("R", Action::ForceRestartTask { task: None }),
      ("e", Action::ShowEditTask),
      ("<C-c>", Action::SendKey { key: ctrl_c }),
      ("a", Action::ShowAddTask),
      ("C", Action::ShowDuplicateTask),
      ("<Space>", Action::ShowTaskMenu),
      ("K", Action::MoveTaskUp),
      ("J", Action::MoveTaskDown),
      ("y", Action::CopyTaskCommand),
      ("d", Action::ShowRemoveTask),
      ("z", Action::Zoom),
      ("?", Action::ToggleKeymapWindow),
      ("v", Action::CopyModeEnter),
    ] {
      self.bind(tasks, keys, action);
    }
    #[cfg(debug_assertions)]
    self.bind(tasks, "T", Action::ToggleTheme);
    for index in 0..8 {
      let keys = format!("<M-{}>", index + 1);
      self.bind(tasks, &keys, Action::SelectTask { index });
    }

    for group in [tasks, copy] {
      for (keys, action) in [
        ("<C-y>", scroll_up(3, ScrollUnit::Line)),
        ("<C-e>", scroll_down(3, ScrollUnit::Line)),
        ("<C-u>", scroll_up(1, ScrollUnit::HalfScreen)),
        ("<C-d>", scroll_down(1, ScrollUnit::HalfScreen)),
        ("<PageUp>", scroll_up(1, ScrollUnit::Screen)),
        ("<PageDown>", scroll_down(1, ScrollUnit::Screen)),
        ("<End>", Action::ScrollToBottom),
      ] {
        self.bind(group, keys, action);
      }
    }

    for (keys, action) in [
      ("<Esc>", Action::CopyModeLeave),
      ("v", Action::CopyModeEnd),
      ("c", Action::CopyModeCopy),
    ] {
      self.bind(copy, keys, action);
    }
    for (arrow, letter, dir) in [
      ("<Up>", "k", CopyMove::Up),
      ("<Right>", "l", CopyMove::Right),
      ("<Down>", "j", CopyMove::Down),
      ("<Left>", "h", CopyMove::Left),
    ] {
      for keys in [arrow, letter] {
        self.bind(copy, keys, Action::CopyModeMove { dir });
      }
    }
  }

  /// The keys after `<C-a>`, for every focus. `h` `j` `k` `l` go by
  /// where things are on screen, the rest are tmux's where it has the
  /// same thing, and `t` leads to the selected task's keys of the task
  /// list.
  fn add_leader_defaults(&mut self) {
    let keys = [
      ("<Tab>", Action::ToggleFocus),
      ("j", Action::NextTask),
      ("k", Action::PrevTask),
      ("h", Action::FocusTasks),
      ("l", Action::FocusTerm),
      ("z", Action::Zoom),
      ("[", Action::CopyModeEnter),
      (":", Action::ShowCommandsMenu),
      (
        "s",
        Action::ShowRunnerSelect {
          tab: RunnerTab::Switch,
        },
      ),
      ("?", Action::ToggleKeymapWindow),
      ("d", Action::Detach),
      ("q", Action::ShowQuit),
      ("bc", Action::CopyTab),
      ("bC", Action::NewTab),
      ("bx", Action::CloseTab),
      ("bu", Action::RestoreTab),
      ("bn", Action::NextTab),
      ("bp", Action::PrevTab),
      ("bb", Action::LastTab),
      ("bm", Action::MoveTab),
      ("op", Action::ToggleAllProjects),
      ("oh", Action::ToggleKeymapWindow),
      ("ts", Action::StartTask { task: None }),
      ("tx", Action::StopTask { task: None }),
      ("tX", Action::KillTask { task: None }),
      ("tr", Action::RestartTask { task: None }),
      ("tR", Action::ForceRestartTask { task: None }),
      ("te", Action::ShowEditTask),
      ("ta", Action::ShowAddTask),
      ("tC", Action::ShowDuplicateTask),
      ("td", Action::ShowRemoveTask),
      ("ty", Action::CopyTaskCommand),
      (OPENER, Action::SendOpener),
    ];
    for (keys, action) in keys {
      self.bind(LEADER, keys, action);
    }
    for index in 0..9 {
      let keys = (index + 1).to_string();
      self.bind(LEADER, &keys, Action::SelectTab { index });
      self.bind(LEADER, &format!("t{keys}"), Action::SelectTask { index });
    }
  }

  /// Build the runtime [`Keymap`] from the merged bindings.
  pub fn build(&self) -> Keymap {
    let mut keymap = Keymap::new();
    for (table, bindings) in &self.tables {
      for (keys, action) in bindings {
        keymap.bind(table, keys.0.clone(), action.clone());
      }
    }
    keymap
  }
}

/// The tables an action opens, a batch's among them.
fn tables_opened<'a>(action: &'a Action, into: &mut Vec<&'a str>) {
  match action {
    Action::OpenTable { table } => into.push(table),
    Action::Batch { cmds } => {
      for cmd in cmds {
        tables_opened(cmd, into);
      }
    }
    _ => (),
  }
}

/// An action: `{action: ..., ...}`, or its bare name for one without
/// fields (`quit` for `{action: quit}`).
pub(crate) fn parse_action(node: &CfgNode<'_>) -> Result<Action> {
  let raw = match node.raw().clone() {
    serde_yaml::Value::String(name) => {
      let mut map = serde_yaml::Mapping::new();
      map.insert("action".into(), name.into());
      serde_yaml::Value::Mapping(map)
    }
    raw => raw,
  };
  serde_yaml::from_value(raw).map_err(|err| node.error(err))
}

fn add_keys(
  into: &mut Bindings,
  node: &CfgNode<'_>,
  warnings: &mut Vec<String>,
) -> Result<()> {
  let obj = node.as_obj()?;
  if let Some(reset) = obj.get("reset")
    && reset.as_bool()?
  {
    into.clear();
  }
  let mut added: Vec<(&str, KeySeq)> = Vec::new();
  for (name, event) in obj.iter() {
    if name == "reset" {
      continue;
    }
    let keys = KeySeq::parse(name)?;
    if event.is_null() {
      into.shift_remove(&keys);
      continue;
    }
    let event = parse_action(&event)?;
    // It takes the place of what it starts, and of what starts it: of
    // a default without a word, of a binding next to it with one.
    added.retain(|(other, bound)| {
      let gives_way = bound.overlaps(&keys);
      if gives_way {
        let dropped =
          format!("'{other}' is dropped for '{name}' (one starts the other)");
        warnings.push(node.error(dropped).to_string());
      }
      !gives_way
    });
    into.retain(|bound, _| !bound.overlaps(&keys));
    into.insert(keys.clone(), event);
    added.push((name, keys));
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use crate::cfg::CfgDoc;
  use crate::console::keymap::{Lookup, Pending, Ran, keys_label};

  use super::*;

  fn merge(config: &mut KeymapConfig, yaml: &str) -> Result<Vec<String>> {
    let value: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
    config.merge(&CfgDoc::from_value(value).root().as_obj().unwrap())
  }

  fn merged(yaml: &str) -> Result<KeymapConfig> {
    let mut config = KeymapConfig::default();
    merge(&mut config, yaml)?;
    Ok(config)
  }

  fn warnings(yaml: &str) -> Vec<String> {
    merge(&mut KeymapConfig::default(), yaml).unwrap()
  }

  fn bound<'a>(
    config: &'a KeymapConfig,
    group: KeymapGroup,
    keys: &str,
  ) -> Option<&'a Action> {
    config.tables[group.table()].get(&KeySeq::parse(keys).unwrap())
  }

  #[test]
  fn end_scrolls_to_the_bottom() {
    let config = KeymapConfig::default();
    for group in [KeymapGroup::Tasks, KeymapGroup::Copy] {
      assert_eq!(
        bound(&config, group, "<End>"),
        Some(&Action::ScrollToBottom)
      );
    }
  }

  #[test]
  fn config_spellings() {
    let config = merged(
      r#"
keymap:
  tasks:
    <q>: detach
    <C-d>: {action: scroll-down, n: 3, unit: line}
    <C-u>: scroll-up
    j: null
    <F2>: show-rename-task
"#,
    )
    .unwrap();
    let tasks = |keys| bound(&config, KeymapGroup::Tasks, keys);
    // A key in `<>` is the key.
    assert_eq!(tasks("q"), Some(&Action::Detach));
    // The name the edit dialog had as the rename dialog.
    assert_eq!(tasks("<F2>"), Some(&Action::ShowEditTask));
    assert_eq!(
      tasks("<C-d>"),
      Some(&Action::ScrollDown {
        n: 3,
        unit: ScrollUnit::Line
      })
    );
    assert_eq!(
      tasks("<C-u>"),
      Some(&Action::ScrollUp {
        n: 1,
        unit: ScrollUnit::HalfScreen
      })
    );
    assert_eq!(tasks("j"), None);
  }

  #[test]
  fn sequences_are_keys_one_after_another() {
    let key = |text| Key::parse(text).unwrap();
    assert_eq!(KeySeq::parse("gg").unwrap().0, [key("<g>"), key("<g>")]);
    assert_eq!(
      KeySeq::parse("<C-w>v<Enter>").unwrap().0,
      [key("<C-w>"), key("<v>"), key("<Enter>")]
    );
    assert_eq!(KeySeq::parse("ё<").unwrap().0, [key("<ё>"), key("<lt>")]);
    assert_eq!(KeySeq::parse("<Opener>").unwrap().0, []);
    assert!(KeySeq::parse("<opener>x").is_err());
    assert!(KeySeq::parse("").is_err());
    assert!(KeySeq::parse("<Bogus>").is_err());
    // A name that lost its `<>` is not five keys.
    for name in ["del", "Enter", "C-r", "F5"] {
      let err = KeySeq::parse(name).unwrap_err().to_string();
      assert!(err.contains(&format!("<{name}>")), "{err}");
    }
    assert!(merged("keymap: {tasks: {del: show-remove-task}}").is_err());
  }

  #[test]
  fn a_binding_replaces_what_it_starts_and_what_starts_it() {
    let config = merged(
      r#"
keymap:
  tasks:
    gg: next-task
    q: null
  leader:
    t: restart-task
"#,
    )
    .unwrap();
    let leader =
      |keys: &str| config.tables[LEADER].get(&KeySeq::parse(keys).unwrap());
    assert_eq!(leader("t"), Some(&Action::RestartTask { task: None }));
    assert_eq!(leader("tr"), None);
    assert_eq!(leader("z"), Some(&Action::Zoom));

    let mut config = merged("keymap: {tasks: {gg: next-task}}").unwrap();
    merge(&mut config, "keymap: {tasks: {g: prev-task}}").unwrap();
    let tasks = |keys| bound(&config, KeymapGroup::Tasks, keys);
    assert_eq!(tasks("g"), Some(&Action::PrevTask));
    assert_eq!(tasks("gg"), None);

    // Of two in one file the later one stays, and the file is told.
    let yaml = "keymap: {tasks: {g: prev-task, gg: next-task, q: null}}";
    let config = merged(yaml).unwrap();
    let tasks = |keys| bound(&config, KeymapGroup::Tasks, keys);
    assert_eq!(tasks("g"), None);
    assert_eq!(tasks("gg"), Some(&Action::NextTask));
    assert_eq!(
      warnings(yaml),
      ["'g' is dropped for 'gg' (one starts the other) at \
         <config>.keymap.tasks"]
    );
    // Taking a default's place is what a config is for.
    assert!(warnings("keymap: {leader: {t: zoom}}").is_empty());
  }

  /// Types the keys, giving the action of the last one with the keys
  /// behind it, and where typing is after them.
  fn type_keys(
    keymap: &Keymap,
    group: KeymapGroup,
    keys: &[Key],
  ) -> (Option<(Action, Ran)>, Pending) {
    let mut pending = Pending::default();
    let mut action = None;
    for key in keys {
      action = match keymap.lookup(group, &mut pending, key) {
        Lookup::Action(action, ran) => Some((action.clone(), ran)),
        Lookup::Prefix | Lookup::None => None,
      };
    }
    (action, pending)
  }

  fn press_keys(
    keymap: &Keymap,
    group: KeymapGroup,
    keys: &[Key],
  ) -> (Option<Action>, Pending) {
    let (ran, pending) = type_keys(keymap, group, keys);
    (ran.map(|(action, _)| action), pending)
  }

  fn press(
    keymap: &Keymap,
    group: KeymapGroup,
    keys: &str,
  ) -> (Option<Action>, Pending) {
    press_keys(keymap, group, &KeySeq::parse(keys).unwrap().0)
  }

  /// The keys behind the action the keys run.
  fn ran(keymap: &Keymap, group: KeymapGroup, keys: &str) -> Ran {
    let keys = KeySeq::parse(keys).unwrap().0;
    type_keys(keymap, group, &keys).0.expect("an action").1
  }

  fn action(keymap: &Keymap, group: KeymapGroup, keys: &str) -> Option<Action> {
    press(keymap, group, keys).0
  }

  #[test]
  fn ctrl_a_opens_the_leader_table() {
    let keymap = KeymapConfig::default().build();
    for group in [KeymapGroup::Tasks, KeymapGroup::Term, KeymapGroup::Copy] {
      assert!(press(&keymap, group, "<C-a>").1.is_active());
      assert_eq!(
        action(&keymap, group, "<C-a><Tab>"),
        Some(Action::ToggleFocus)
      );
      assert_eq!(
        action(&keymap, group, "<C-a>tr"),
        Some(Action::RestartTask { task: None })
      );
      // Twice, it is sent on.
      let sent = action(&keymap, group, "<C-a><C-a>");
      assert_eq!(sent, Some(Action::SendOpener));
      assert_eq!(ran(&keymap, group, "<C-a><C-a>").opener, [key("<C-a>")]);
    }
    let toggle = keymap.keys(KeymapGroup::Term, &Action::ToggleFocus);
    assert_eq!(keys_label(&toggle.unwrap()), "C-a Tab");
    let sent = keymap.keys(KeymapGroup::Term, &Action::SendOpener);
    assert_eq!(keys_label(&sent.unwrap()), "C-a C-a");
  }

  #[test]
  fn tabs_and_tasks_have_distinct_leader_keys_in_every_focus() {
    let map = KeymapConfig::default().build();
    for group in [KeymapGroup::Tasks, KeymapGroup::Term, KeymapGroup::Copy] {
      for (keys, want) in [
        ("bc", Action::CopyTab),
        ("bC", Action::NewTab),
        ("bx", Action::CloseTab),
        ("bu", Action::RestoreTab),
        ("bm", Action::MoveTab),
        ("bb", Action::LastTab),
        ("bn", Action::NextTab),
        ("bp", Action::PrevTab),
        ("op", Action::ToggleAllProjects),
        ("oh", Action::ToggleKeymapWindow),
        ("1", Action::SelectTab { index: 0 }),
        ("9", Action::SelectTab { index: 8 }),
        ("t1", Action::SelectTask { index: 0 }),
        ("t9", Action::SelectTask { index: 8 }),
      ] {
        assert_eq!(action(&map, group, &format!("<C-a>{keys}")), Some(want));
      }
    }
    assert_eq!(
      action(&map, KeymapGroup::Tasks, "A"),
      Some(Action::ToggleAllProjects)
    );
    assert_eq!(action(&map, KeymapGroup::Term, "A"), None);
  }

  #[test]
  fn any_binding_opens_any_table() {
    let yaml = r#"
keymap:
  global:
    <C-a>: null
    <C-b>: {action: open-table, table: leader}
  tasks:
    <Space>: {action: open-table, table: leader}
  leader:
    w: {action: open-table, table: window}
  window:
    l: focus-term
"#;
    assert_eq!(warnings(yaml), Vec::<String>::new());
    let keymap = merged(yaml).unwrap().build();
    let group = KeymapGroup::Tasks;
    assert_eq!(action(&keymap, group, "<C-b>z"), Some(Action::Zoom));
    assert_eq!(action(&keymap, group, "<Space>z"), Some(Action::Zoom));
    assert_eq!(action(&keymap, group, "<C-b>wl"), Some(Action::FocusTerm));
    assert_eq!(press(&keymap, group, "<C-b>w").1.opener(), [key("<w>")]);
    // Each opener is sent on by itself twice.
    for keys in ["<C-b><C-b>", "<Space><Space>"] {
      assert_eq!(action(&keymap, group, keys), Some(Action::SendOpener));
    }
    // `<C-a>` is a key like any other then, and goes to the task.
    assert_eq!(action(&keymap, KeymapGroup::Term, "<C-a>"), None);
    let zoom = keymap.keys(KeymapGroup::Term, &Action::Zoom).unwrap();
    assert_eq!(keys_label(&zoom), "C-b z");
  }

  #[test]
  fn global_is_over_the_groups() {
    let yaml = "keymap: {global: {j: zoom}, term: {<C-a>: toggle-focus}}";
    let keymap = merged(yaml).unwrap().build();
    assert_eq!(action(&keymap, KeymapGroup::Tasks, "j"), Some(Action::Zoom));
    // The leader stays the leader.
    let (bound, pending) = press(&keymap, KeymapGroup::Term, "<C-a>");
    assert_eq!(bound, None);
    assert!(pending.is_active());
  }

  #[test]
  fn hints_skip_keys_another_table_takes() {
    let yaml = "keymap: {global: {j: zoom, g: quit}, tasks: {gg: show-quit}}";
    let keymap = merged(yaml).unwrap().build();
    let tasks = KeymapGroup::Tasks;
    // `j` zooms now; `<Down>` is still the next task.
    let next = keymap.keys(tasks, &Action::NextTask).unwrap();
    assert_eq!(keys_label(&next), "Down");
    assert_eq!(keymap.keys(tasks, &Action::ShowQuit).unwrap(), [key("<q>")]);
    assert!(!keymap.prefix_keys(tasks).contains(&&key("<g>")));
  }

  #[test]
  fn a_batch_opens_a_table_with_its_keys() {
    let yaml = r#"
keymap:
  global:
    <F2>:
      action: batch
      cmds: [{action: zoom}, {action: open-table, table: win}]
  win:
    <opener>: send-opener
"#;
    assert_eq!(warnings(yaml), Vec::<String>::new());
    let keymap = merged(yaml).unwrap().build();
    let group = KeymapGroup::Term;
    let ran = ran(&keymap, group, "<F2>");
    assert_eq!(ran.keys, [key("<F2>")]);
    // As the console opens it, running the batch.
    let mut pending = Pending::default();
    pending.open("win", ran.keys);
    let Lookup::Action(action, ran) =
      keymap.lookup(group, &mut pending, &key("<F2>"))
    else {
      panic!("no action");
    };
    assert_eq!(action, &Action::SendOpener);
    assert_eq!(ran.opener, [key("<F2>")]);
  }

  #[test]
  fn only_a_tables_binding_has_an_opener() {
    let keymap = merged("keymap: {term: {<F5>: send-opener}}")
      .unwrap()
      .build();
    let group = KeymapGroup::Term;
    assert_eq!(action(&keymap, group, "<C-a>z"), Some(Action::Zoom));
    assert_eq!(ran(&keymap, group, "<F5>").opener, []);
  }

  #[test]
  fn a_keymap_with_an_error_is_not_taken_at_all() {
    let mut config = KeymapConfig::default();
    let yaml = "keymap: {global: {<F1>: zoom}, tasks: {<Bogus>: quit}}";
    assert!(merge(&mut config, yaml).is_err());
    assert_eq!(bound(&config, KeymapGroup::Global, "<F1>"), None);
  }

  #[test]
  fn tables_nothing_opens_are_told() {
    assert_eq!(
      warnings("keymap: {lader: {x: zoom}}"),
      ["no binding opens the table 'lader' at <config>.keymap"]
    );
    assert_eq!(
      warnings("keymap: {global: {<F1>: {action: open-table, table: nope}}}"),
      ["open-table names no table 'nope' at <config>.keymap"]
    );
  }

  /// A key of another layout, with the US key in its place.
  fn ru(code: char, base: char, mods: KeyMods) -> Key {
    Key {
      base: Some(base),
      ..Key::new(KeyCode::Char(code), mods)
    }
  }

  #[test]
  fn keys_hold_on_another_layout() {
    let keymap = KeymapConfig::default().build();
    let ctrl_f = ru('ф', 'a', KeyMods::CONTROL);
    let none = KeyMods::NONE;
    for group in [KeymapGroup::Tasks, KeymapGroup::Term, KeymapGroup::Copy] {
      let zoom = [ctrl_f.clone(), ru('я', 'z', none)];
      assert_eq!(press_keys(&keymap, group, &zoom).0, Some(Action::Zoom));
      let restart = [ctrl_f.clone(), ru('е', 't', none), ru('к', 'r', none)];
      assert_eq!(
        press_keys(&keymap, group, &restart).0,
        Some(Action::RestartTask { task: None })
      );
      // The opener is kept as it matched, and sent on so.
      let twice = [ctrl_f.clone(), ctrl_f.clone()];
      let (sent, _) = type_keys(&keymap, group, &twice);
      let (sent, ran) = sent.unwrap();
      assert_eq!(sent, Action::SendOpener);
      assert_eq!(ran.opener, [key("<C-a>")]);
    }
    let tasks = KeymapGroup::Tasks;
    let next = [ru('о', 'j', none)];
    assert_eq!(press_keys(&keymap, tasks, &next).0, Some(Action::NextTask));
    // Text typed in the terminal is not taken.
    let (bound, pending) = press_keys(&keymap, KeymapGroup::Term, &next);
    assert_eq!(bound, None);
    assert!(!pending.is_active());

    // A Latin layout's keys are what they type: AZERTY has q where a US
    // layout has a, and w where it has z.
    let ctrl_q = [ru('q', 'a', KeyMods::CONTROL)];
    let (bound, pending) = press_keys(&keymap, KeymapGroup::Term, &ctrl_q);
    assert_eq!(bound, None);
    assert!(!pending.is_active());
    assert_eq!(press_keys(&keymap, tasks, &[ru('w', 'z', none)]).0, None);

    // A binding of the key as typed comes first.
    let keymap = merged("keymap: {tasks: {о: zoom}}").unwrap().build();
    assert_eq!(press_keys(&keymap, tasks, &next).0, Some(Action::Zoom));
  }

  #[test]
  fn classic_toggles_the_focus_with_ctrl_a() {
    let keymap = KeymapConfig::classic().build();
    for group in [KeymapGroup::Tasks, KeymapGroup::Term, KeymapGroup::Copy] {
      assert_eq!(action(&keymap, group, "<C-a>"), Some(Action::ToggleFocus));
    }
  }

  fn key(text: &str) -> Key {
    Key::parse(text).unwrap()
  }
}
