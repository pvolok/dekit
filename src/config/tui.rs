use anyhow::{Result, bail};

use crate::cfg::{CfgCx, CfgNode, CfgObj, FromCfg};
use crate::config::keymap::parse_action;
use crate::console::action::{Action, TaskRef};
use crate::kernel::task::TaskKind;

const DEFAULT_SIDEBAR_WIDTH: usize = 30;
const DEFAULT_SIDEBAR_TITLE: &str = "Tasks";

#[derive(Clone)]
pub struct TuiConfig {
  pub sidebar: SidebarConfig,
  pub tips: TipsConfig,
  pub zoom_tip: bool,
  pub theme: ThemeMode,
  /// What the console does when something happens to a task.
  pub on: EventBindings,
}

/// `tui.on`: the bindings of each event, each run in turn when its `if`
/// matches.
#[derive(Clone, Debug)]
pub struct EventBindings {
  pub task_exit: Vec<EventBinding>,
  pub task_bell: Vec<EventBinding>,
  pub task_notify: Vec<EventBinding>,
}

#[derive(Clone, Debug)]
pub struct EventBinding {
  pub filter: ExitFilter,
  pub action: Action,
}

/// Which of a task's run ends a binding is for; every one given must
/// match.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ExitFilter {
  /// The run exited with 0 and got ready in time.
  pub ok: Option<bool>,
  /// The run was asked to stop.
  pub asked: Option<bool>,
  pub kind: Option<TaskKind>,
}

impl ExitFilter {
  pub fn matches(&self, ok: bool, asked: bool, kind: TaskKind) -> bool {
    self.ok.is_none_or(|want| want == ok)
      && self.asked.is_none_or(|want| want == asked)
      && self.kind.is_none_or(|want| want == kind)
  }
}

impl EventBindings {
  pub(crate) fn builtin() -> Self {
    let attention = || Action::Attention {
      task: Some(TaskRef::Event),
    };
    let always = |action| EventBinding {
      filter: ExitFilter::default(),
      action,
    };
    EventBindings {
      task_exit: vec![EventBinding {
        filter: ExitFilter {
          ok: Some(false),
          asked: Some(false),
          kind: None,
        },
        action: attention(),
      }],
      task_bell: vec![always(Action::Bell), always(attention())],
      task_notify: vec![
        always(Action::Notify {
          title: None,
          body: None,
          urgency: None,
        }),
        always(attention()),
      ],
    }
  }

  /// Takes `tui.on`: an event given takes the place of its bindings,
  /// `null` leaves it none.
  fn merge(&mut self, node: &CfgNode<'_>) -> Result<()> {
    let obj = node.as_obj()?;
    obj.known_keys(&["task-exit", "task-bell", "task-notify"])?;
    for (name, node) in obj.iter() {
      let exit = name == "task-exit";
      let bindings = match node.is_null() {
        true => Vec::new(),
        false => bindings(&node, exit)?,
      };
      match name {
        "task-exit" => self.task_exit = bindings,
        "task-bell" => self.task_bell = bindings,
        _ => self.task_notify = bindings,
      }
    }
    Ok(())
  }
}

/// A binding, or a list of them: an action, or `{if, do}` (`task-exit`
/// only) with an action or a list of them to run in turn.
fn bindings(node: &CfgNode<'_>, exit: bool) -> Result<Vec<EventBinding>> {
  match node.is_sequence() {
    true => node
      .as_arr()?
      .iter()
      .map(|node| binding(&node, exit))
      .collect(),
    false => Ok(vec![binding(node, exit)?]),
  }
}

fn binding(node: &CfgNode<'_>, exit: bool) -> Result<EventBinding> {
  let conditional = node.as_obj().is_ok_and(|obj| obj.get("do").is_some());
  if !conditional {
    return Ok(EventBinding {
      filter: ExitFilter::default(),
      action: parse_action(node)?,
    });
  }
  let obj = node.as_obj()?;
  obj.known_keys(&["if", "do"])?;
  let filter = match obj.get("if") {
    Some(_) if !exit => bail!(node.error("only task-exit takes 'if'")),
    Some(node) => exit_filter(&node)?,
    None => ExitFilter::default(),
  };
  let action = obj.get("do").expect("checked");
  let action = match action.is_sequence() {
    true => Action::Batch {
      cmds: (action.as_arr()?.iter())
        .map(|node| parse_action(&node))
        .collect::<Result<_>>()?,
    },
    false => parse_action(&action)?,
  };
  Ok(EventBinding { filter, action })
}

fn exit_filter(node: &CfgNode<'_>) -> Result<ExitFilter> {
  let obj = node.as_obj()?;
  obj.known_keys(&["ok", "asked", "kind"])?;
  let flag = |key| obj.get(key).map(|node| node.as_bool()).transpose();
  let kind = match obj.get("kind") {
    None => None,
    Some(node) => Some(match node.as_str()? {
      "service" => TaskKind::Service,
      "job" => TaskKind::Job,
      _ => bail!(node.error("expected service or job")),
    }),
  };
  Ok(ExitFilter {
    ok: flag("ok")?,
    asked: flag("asked")?,
    kind,
  })
}

/// The console's colors: `auto` follows the attached terminal's
/// background, light or dark.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ThemeMode {
  #[default]
  Auto,
  Dark,
  Light,
}

impl ThemeMode {
  pub fn parse(s: &str) -> Option<Self> {
    match s {
      "auto" => Some(ThemeMode::Auto),
      "dark" => Some(ThemeMode::Dark),
      "light" => Some(ThemeMode::Light),
      _ => None,
    }
  }
}

impl FromCfg for ThemeMode {
  fn from_cfg(node: &CfgNode<'_>, _cx: &CfgCx) -> Result<Self> {
    match node.raw().as_str().and_then(ThemeMode::parse) {
      Some(mode) => Ok(mode),
      None => bail!(node.error("expected auto, dark, or light")),
    }
  }
}

#[derive(Clone)]
pub struct SidebarConfig {
  pub title: String,
  pub width: usize,
}

#[derive(Clone)]
pub struct TipsConfig {
  pub show: bool,
}

impl TuiConfig {
  pub(crate) fn builtin() -> Self {
    TuiConfig {
      sidebar: SidebarConfig {
        title: DEFAULT_SIDEBAR_TITLE.to_string(),
        width: DEFAULT_SIDEBAR_WIDTH,
      },
      tips: TipsConfig { show: true },
      zoom_tip: true,
      theme: ThemeMode::Auto,
      on: EventBindings::builtin(),
    }
  }

  pub(crate) fn merge(&mut self, obj: &CfgObj<'_>, cx: &CfgCx) -> Result<()> {
    let tui_obj = match obj.get("tui") {
      Some(node) => node.as_obj()?,
      None => return Ok(()),
    };
    tui_obj.known_keys(&["sidebar", "tips", "zoom_tip", "theme", "on"])?;

    if let Some(pl) = tui_obj.get("sidebar") {
      let pl = pl.as_obj()?;
      pl.known_keys(&["title", "width"])?;
      self.sidebar.title =
        pl.default("title", self.sidebar.title.clone(), cx)?;
      self.sidebar.width = pl.default("width", self.sidebar.width, cx)?;
    }

    if let Some(tips) = tui_obj.get("tips") {
      let tips = tips.as_obj()?;
      tips.known_keys(&["show"])?;
      self.tips.show = tips.default("show", self.tips.show, cx)?;
    }

    self.zoom_tip = tui_obj.default("zoom_tip", self.zoom_tip, cx)?;
    self.theme = tui_obj.default("theme", self.theme, cx)?;

    if let Some(on) = tui_obj.get("on") {
      // All of it or none: an error leaves the bindings as they were.
      let mut bindings = self.on.clone();
      bindings.merge(&on)?;
      self.on = bindings;
    }

    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use crate::cfg::{CfgCx, CfgDoc};

  use super::*;

  fn merged(yaml: &str) -> Result<TuiConfig> {
    let value: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
    let cx = CfgCx::new(std::path::PathBuf::from("."));
    let doc = CfgDoc::from_value(value);
    let mut config = TuiConfig::builtin();
    config.merge(&doc.root().as_obj().unwrap(), &cx)?;
    Ok(config)
  }

  #[test]
  fn theme_defaults_to_auto_and_takes_each_value() {
    assert_eq!(TuiConfig::builtin().theme, ThemeMode::Auto);
    assert_eq!(merged("tui: {}").unwrap().theme, ThemeMode::Auto);
    assert_eq!(merged("tui: {theme: auto}").unwrap().theme, ThemeMode::Auto);
    assert_eq!(merged("tui: {theme: dark}").unwrap().theme, ThemeMode::Dark);
    assert_eq!(
      merged("tui: {theme: light}").unwrap().theme,
      ThemeMode::Light
    );
    let err = merged("tui: {theme: solarized}").err().unwrap();
    assert!(
      format!("{err:#}").contains("auto, dark, or light"),
      "{err:#}"
    );
  }

  #[test]
  fn on_binds_actions_to_events() {
    let builtin = TuiConfig::builtin().on;
    let fail = ExitFilter {
      ok: Some(false),
      asked: Some(false),
      kind: None,
    };
    assert_eq!(builtin.task_exit.len(), 1);
    assert_eq!(builtin.task_exit[0].filter, fail);
    assert_eq!(builtin.task_bell.len(), 2);

    let on = merged(
      "tui:
  on:
    task-exit:
      - {if: {asked: false, ok: false}, do: [bell, {action: attention, task: $event}]}
      - {if: {kind: job, ok: true}, do: {action: notify, title: Built}}
    task-bell: null",
    )
    .unwrap()
    .on;
    let actions: Vec<_> = on.task_exit.iter().map(|b| &b.action).collect();
    assert_eq!(
      actions,
      [
        &Action::Batch {
          cmds: vec![
            Action::Bell,
            Action::Attention {
              task: Some(TaskRef::Event),
            },
          ],
        },
        &Action::Notify {
          title: Some("Built".into()),
          body: None,
          urgency: None,
        },
      ]
    );
    assert_eq!(on.task_exit[0].filter, fail);
    let done = &on.task_exit[1].filter;
    assert!(done.matches(true, false, TaskKind::Job));
    assert!(!done.matches(true, false, TaskKind::Service));
    assert!(!done.matches(false, false, TaskKind::Job));
    assert!(on.task_bell.is_empty());
    // Left out, an event keeps its bindings.
    assert_eq!(on.task_notify.len(), 2);

    let err = merged("tui: {on: {task-bell: {if: {ok: true}, do: bell}}}");
    let err = format!("{:#}", err.err().unwrap());
    assert!(err.contains("only task-exit takes 'if'"), "{err}");
    let err = merged("tui: {on: {task-exit: {if: {code: 1}, do: bell}}}");
    let err = format!("{:#}", err.err().unwrap());
    assert!(err.contains("unknown field 'code'"), "{err}");
  }
}
