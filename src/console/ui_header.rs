use unicode_width::UnicodeWidthStr;

use crate::console::theme::Theme;
use crate::runner::{RunnerKind, RunnerSpec};
use crate::term::{Grid, Rgb, grid::Rect, style::Style};

/// The badge at the bar's left end. `≡` is in every monospace font and
/// reads as "menu".
const LOGO: &str = " ≡ dekit ";

/// How far a hovered cell's background moves toward the text color.
const HOVER: u8 = 24;

pub struct TabLabel {
  pub number: String,
  pub project: String,
  pub title: String,
  pub attention: bool,
}

impl TabLabel {
  fn width(&self) -> usize {
    // Outer padding, number, project and optional title.
    2 + self.number.len()
      + 1
      + self.project.width()
      + usize::from(!self.title.is_empty())
      + self.title.width()
      + usize::from(self.attention) * 2
  }

  fn draw(&self, grid: &mut Grid, hit: Rect, style: Style, theme: &Theme) {
    let mut cells = if hit.width >= 4 {
      hit.inner((0, 1))
    } else {
      hit
    };
    let number = style.fg(theme.block.dim.into()).set_bold(false);
    grid.draw_text(
      cells.take_left(self.number.len() as u16),
      &self.number,
      number,
    );
    if self.attention && cells.width >= 2 {
      let mark = cells.take_right(2);
      grid.draw_text(
        mark,
        " !",
        style.fg(theme.tasks.attention.into()).set_bold(true),
      );
    }
    cells.take_left(1);

    // Leave room for the task even when the project name is long.
    let project = style.fg(theme.block.header_project.into());
    if self.title.is_empty() || cells.width < 3 {
      draw_name(grid, cells, &self.project, project);
      return;
    }
    let available = cells.width as usize - 1;
    let reserved = self.title.width().min(available.div_ceil(2));
    let width = self.project.width().min(available - reserved);
    draw_name(grid, cells.take_left(width as u16), &self.project, project);
    cells.take_left(1);
    draw_name(grid, cells, &self.title, style);
  }
}

fn draw_name(grid: &mut Grid, mut cells: Rect, name: &str, style: Style) {
  if name.width() > cells.width as usize {
    grid.draw_text(cells.take_right(1), "…", style);
  }
  grid.draw_text(cells, name, style);
}

/// Give short labels their natural width, then share the rest among long
/// ones. Drawing order should not decide which titles get cut off.
fn tab_widths(tabs: &[TabLabel], mut available: usize) -> Vec<usize> {
  let mut widths: Vec<_> = tabs.iter().map(TabLabel::width).collect();
  if widths.iter().sum::<usize>() > available {
    let mut order: Vec<_> = (0..tabs.len()).collect();
    order.sort_unstable_by_key(|&i| widths[i]);
    for (n, index) in order.into_iter().enumerate() {
      widths[index] = widths[index].min(available / (tabs.len() - n));
      available -= widths[index];
    }
  }
  widths
}

/// What the header bar shows: the runner in focus, and the dekit versions
/// of it and of the console.
pub struct HeaderInfo<'a> {
  pub runner: Option<&'a RunnerSpec>,
  /// Whether there is a dekit to update, as in `dekit mprocs` there is
  /// not.
  pub updates: bool,
  pub tabs: &'a [TabLabel],
  pub active: usize,
  pub moving: bool,
  /// The runner's own dekit version.
  pub version: &'a str,
  /// The console's.
  pub client_version: &'a str,
  /// Where the mouse is, for the hover highlight.
  pub hover: Option<(u16, u16)>,
  /// A control drawn highlighted whatever the mouse does: the one whose
  /// menu is open.
  pub held: Option<Rect>,
}

/// The clickable cells of the bar as last drawn.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HeaderHits {
  /// The `dekit` badge; a click opens the main menu.
  pub logo: Option<Rect>,
  /// The runner name; a click opens the runner selector.
  pub runner: Option<Rect>,
  /// The versions; a click opens what there is to update.
  pub version: Option<Rect>,
  pub tabs: Vec<(Rect, usize)>,
  pub add: Option<Rect>,
}

/// The name a runner goes by in the bar: its root's last component, or
/// `host`.
pub fn runner_name(runner: &RunnerSpec) -> String {
  match runner.kind {
    RunnerKind::Host => "host".to_string(),
    RunnerKind::Project => runner
      .root
      .file_name()
      .map(|name| name.to_string_lossy().into_owned())
      .unwrap_or_else(|| runner.root.display().to_string()),
  }
}

/// Draws the bar and returns where its clickable parts went.
pub fn render_header(
  area: Rect,
  grid: &mut Grid,
  info: &HeaderInfo,
  theme: &Theme,
) -> HeaderHits {
  let mut hits = HeaderHits::default();
  if area.height == 0 {
    return hits;
  }
  let block = &theme.block;
  let hovered = |hit: Rect| {
    info.hover.is_some_and(|(x, y)| hit.contains(x, y))
      || info.held.is_some_and(|held| hit.contains(held.x, held.y))
  };
  let bg = block.header_bg.into();
  let on_bg = |fg: Rgb| Style::default().bg(bg).fg(fg.into());
  let text = on_bg(block.text);
  let dim = on_bg(block.dim);
  grid.fill_area(area, ' ', text);

  // Right side first, so the left gets whatever is left.
  let mut line = area;
  let mut right: Vec<(String, Style)> = vec![(" ".to_string(), dim)];
  if info.client_version != info.version {
    let client = format!("client v{} ≠ ", info.client_version);
    right.push((client, on_bg(block.key)));
  }
  right.push((format!("v{} ", info.version), dim));
  let right_w: usize = right.iter().map(|(s, _)| s.width()).sum();
  // Let the tabs use the whole row before shortening their labels.
  let tabbed = info.tabs.len() > 1;
  let tabs_w = info.tabs.iter().map(TabLabel::width).sum::<usize>()
    + info.tabs.len().saturating_sub(1);
  let version_fits = !tabbed
    || LOGO.width() + tabs_w + 3 + right_w + if info.moving { 6 } else { 0 }
      <= line.width as usize;
  let mut right_area = line.take_right(if version_fits {
    right_w.min(line.width as usize) as u16
  } else {
    0
  });
  hits.version = (version_fits && info.updates).then_some(right_area);
  let lit = hits.version.is_some_and(hovered);
  for (s, style) in &right {
    let mut style = *style;
    if lit {
      style = style.bg(block.header_bg.blend(block.text, HOVER).into());
    }
    grid.draw_text(right_area.take_left(s.width() as u16), s, style);
  }

  let logo_width = if tabbed {
    line
      .width
      .saturating_sub(if info.moving { 10 } else { 4 })
      .min(LOGO.width() as u16)
  } else {
    LOGO.width() as u16
  };
  let logo = line.take_left(logo_width);
  let mut logo_bg = block.logo_bg;
  if hovered(logo) {
    logo_bg = logo_bg.blend(block.logo_fg, HOVER);
  }
  grid.draw_text(
    logo,
    LOGO,
    Style::default()
      .bg(logo_bg.into())
      .fg(block.logo_fg.into())
      .set_bold(true),
  );
  hits.logo = Some(logo);

  if tabbed {
    if info.moving {
      let badge = line.take_left(6.min(line.width.saturating_sub(3)));
      grid.draw_text(badge, " MOVE ", block.panel(true).alert);
    }
    // Draw a contiguous range that includes the active tab. When the
    // full labels fit they take only their own width.
    let plus = if line.width >= 8 { 3 } else { 0 };
    let available = (line.width - plus) as usize;
    let total = info.tabs.len();
    let count = if tabs_w <= available {
      total
    } else {
      (available.saturating_sub(2) / 12).clamp(1, total)
    };
    let first = info.active.saturating_sub(count / 2).min(total - count);
    let end = first + count;
    let left = first > 0 && available > 3;
    let right = end < total && available > 3;
    let budget =
      available - usize::from(left) - usize::from(right) - (count - 1);
    let widths = tab_widths(&info.tabs[first..end], budget);
    if left {
      grid.draw_text(line.take_left(1), "‹", dim);
    }
    for (offset, width) in widths.into_iter().enumerate() {
      let index = first + offset;
      if offset > 0 {
        grid.draw_text(line.take_left(1), "│", dim);
      }
      let label = &info.tabs[index];
      let active = index == info.active;
      let hit = line.take_left(width as u16);
      let bg = if active {
        block.bg
      } else if hovered(hit) {
        block.header_bg.blend(block.text, HOVER)
      } else {
        block.header_bg
      };
      let style = text.bg(bg.into()).set_bold(active);
      grid.fill_area(hit, ' ', style);
      label.draw(grid, hit, style, theme);
      hits.tabs.push((hit, index));
    }
    if right {
      grid.draw_text(line.take_left(1), "›", dim);
    }
    if plus > 0 {
      let hit = line.take_left(plus);
      grid.draw_text(
        hit,
        " + ",
        if hovered(hit) { on_bg(block.key) } else { dim },
      );
      hits.add = Some(hit);
    }
    return hits;
  }

  let Some(runner) = info.runner else {
    return hits;
  };
  let name = runner_name(runner);
  let caption = format!(" {name} ");
  if caption.width() > line.width as usize {
    return hits;
  }
  let hit = line.take_left(caption.width() as u16);
  let mut project_bg = block.header_bg;
  if hovered(hit) {
    project_bg = project_bg.blend(block.text, HOVER);
  }
  let project = Style::default()
    .bg(project_bg.into())
    .fg(block.header_project.into())
    .set_bold(true);
  grid.fill_area(hit, ' ', project);
  let mut cells = hit;
  cells.take_left(1);
  grid.draw_text(cells.take_left(name.width() as u16), &name, project);
  hits.runner = Some(hit);
  hits
}

#[cfg(test)]
mod tests {
  use std::path::PathBuf;

  use super::*;
  use crate::term::{Size, grid::Pos};

  fn row_text(grid: &Grid) -> String {
    let mut out = grid.row_text(0);
    while out.chars().count() < grid.size().width as usize {
      out.push(' ');
    }
    out
  }

  fn bg_at(grid: &Grid, col: u16) -> crate::term::Color {
    grid.style_at(Pos { col, row: 0 }).unwrap().bg
  }

  fn spec(kind: RunnerKind, root: &str) -> RunnerSpec {
    RunnerSpec {
      kind,
      root: PathBuf::from(root),
    }
  }

  fn grid(width: u16) -> Grid {
    Grid::new(Size { width, height: 1 }, 0)
  }

  fn app_info<'a>(
    runner: Option<&'a RunnerSpec>,
    hover: Option<(u16, u16)>,
  ) -> HeaderInfo<'a> {
    HeaderInfo {
      runner,
      updates: runner.is_some(),
      tabs: &[],
      active: 0,
      moving: false,
      version: "0.10.1",
      client_version: "0.10.1",
      hover,
      held: None,
    }
  }

  #[test]
  fn names_the_project_and_offers_it_for_clicking() {
    let mut grid = grid(40);
    let runner = spec(RunnerKind::Project, "/home/me/app");
    let hits = render_header(
      grid.area(),
      &mut grid,
      &app_info(Some(&runner), None),
      &Theme::dark(),
    );
    assert_eq!(row_text(&grid), " ≡ dekit  app                   v0.10.1 ");
    assert_eq!(hits.logo, Some(Rect::new(0, 0, 9, 1)));
    assert_eq!(hits.runner, Some(Rect::new(9, 0, 5, 1)));
  }

  #[test]
  fn tabs_replace_the_selector_and_keep_the_active_number_visible() {
    let runner = spec(RunnerKind::Project, "/home/me/app");
    let tabs = [
      TabLabel {
        number: "1".into(),
        project: "app".into(),
        attention: false,
        title: "server".into(),
      },
      TabLabel {
        number: "2".into(),
        project: "app".into(),
        attention: false,
        title: "日誌".into(),
      },
      TabLabel {
        number: "3".into(),
        project: "db".into(),
        attention: false,
        title: "sql".into(),
      },
    ];
    let info = HeaderInfo {
      tabs: &tabs,
      active: 2,
      ..app_info(Some(&runner), None)
    };
    for theme in [Theme::dark(), Theme::light()] {
      let mut wide = grid(90);
      let hits = render_header(wide.area(), &mut wide, &info, &theme);
      assert!(hits.runner.is_none() && hits.version.is_some());
      assert_eq!(hits.tabs.len(), 3);
      assert!(
        row_text(&wide).contains(" 1 app server │ 2 app 日誌 │ 3 db sql  + ")
      );
      for (rect, index) in hits.tabs {
        let active = index == info.active;
        let block = &theme.block;
        let at = |offset| {
          wide
            .style_at(Pos {
              col: rect.x + offset,
              row: 0,
            })
            .unwrap()
        };
        assert_eq!(at(1).fg, block.dim.into());
        assert!(!at(1).bold());
        assert_eq!(at(3).fg, block.header_project.into());
        assert_eq!(at(3).bold(), active);
        let title = at(4 + tabs[index].project.width() as u16);
        assert_eq!(title.fg, block.text.into());
        assert_eq!(title.bold(), active);
        assert_eq!(
          title.bg,
          if active { block.bg } else { block.header_bg }.into()
        );
      }
      assert!(hits.add.is_some());
    }
    let theme = Theme::dark();
    for width in 1..50 {
      let mut small = grid(width);
      let hits = render_header(small.area(), &mut small, &info, &theme);
      assert!(hits.version.is_none());
      assert!(hits.tabs.iter().any(|(rect, i)| *i == 2 && rect.width > 0));
      assert!(row_text(&small).contains('3'));
    }
  }

  #[test]
  fn spare_width_is_given_to_longer_labels_even_on_the_left() {
    let label = |title: &str| TabLabel {
      number: "1".into(),
      project: "a".into(),
      title: title.into(),
      attention: false,
    };
    let long = label("a very long task");
    let short = label("b");
    assert_eq!(tab_widths(&[long, short], 25), [18, 7]);
  }

  #[test]
  fn overflow_marks_bound_the_visible_tabs_and_keep_attention_visible() {
    let tabs: Vec<_> = (1..=9)
      .map(|i| TabLabel {
        number: i.to_string(),
        project: "project".into(),
        title: "long task".into(),
        attention: i == 4,
      })
      .collect();
    let mut bar = grid(52);
    let info = HeaderInfo {
      tabs: &tabs,
      active: 4,
      ..app_info(None, None)
    };
    let hits = render_header(bar.area(), &mut bar, &info, &Theme::dark());
    let line = row_text(&bar);
    assert!(
      line.contains("‹ 4") && line.contains("! │ 5") && line.contains("› + "),
      "{line}"
    );
    assert_eq!(
      hits.tabs.iter().map(|(_, i)| *i).collect::<Vec<_>>(),
      [3, 4, 5]
    );
    assert!(hits.tabs.iter().all(|(rect, index)| {
      line.chars().nth(rect.x as usize + 1)
        == char::from_digit(*index as u32 + 1, 10)
    }));
  }

  #[test]
  fn short_names_fit_at_their_exact_width() {
    let label = TabLabel {
      number: "1".into(),
      project: "a".into(),
      attention: false,
      title: "b".into(),
    };
    let mut row = grid(label.width() as u16);
    label.draw(
      &mut row,
      Rect::new(0, 0, 7, 1),
      Style::default(),
      &Theme::light(),
    );
    assert_eq!(row_text(&row), " 1 a b ");
  }

  #[test]
  fn a_long_project_leaves_the_task_visible() {
    let label = TabLabel {
      number: "2".into(),
      project: "development".into(),
      attention: false,
      title: "logs".into(),
    };
    let mut narrow = grid(14);
    let hit = narrow.area();
    label.draw(&mut narrow, hit, Style::default(), &Theme::dark());
    assert_eq!(row_text(&narrow), " 2 deve… logs ");
  }

  #[test]
  fn the_mouse_lightens_what_it_is_over() {
    let theme = Theme::dark();
    let runner = spec(RunnerKind::Project, "/home/me/app");
    let mut plain = grid(40);
    render_header(
      plain.area(),
      &mut plain,
      &app_info(Some(&runner), None),
      &theme,
    );
    let mut over_logo = grid(40);
    render_header(
      over_logo.area(),
      &mut over_logo,
      &app_info(Some(&runner), Some((3, 0))),
      &theme,
    );
    let mut over_name = grid(40);
    render_header(
      over_name.area(),
      &mut over_name,
      &app_info(Some(&runner), Some((10, 0))),
      &theme,
    );

    assert_eq!(bg_at(&plain, 3), theme.block.logo_bg.into());
    assert_ne!(bg_at(&over_logo, 3), bg_at(&plain, 3));
    assert_eq!(bg_at(&over_logo, 10), bg_at(&plain, 10), "name untouched");
    assert_ne!(bg_at(&over_name, 10), bg_at(&plain, 10));
    assert_eq!(bg_at(&over_name, 3), bg_at(&plain, 3), "logo untouched");
    assert_eq!(bg_at(&over_name, 20), bg_at(&plain, 20), "bar untouched");
    assert_eq!(row_text(&over_name), row_text(&plain));

    // Held, the badge stays lit with the mouse elsewhere.
    let mut held = grid(40);
    render_header(
      held.area(),
      &mut held,
      &HeaderInfo {
        held: Some(Rect::new(0, 0, 9, 1)),
        ..app_info(Some(&runner), Some((30, 0)))
      },
      &theme,
    );
    assert_eq!(bg_at(&held, 3), bg_at(&over_logo, 3));
  }

  #[test]
  fn tells_the_two_versions_apart_and_offers_an_update() {
    let mut grid = grid(70);
    let runner = spec(RunnerKind::Host, "/home/me/.config/dekit/host");
    let hits = render_header(
      grid.area(),
      &mut grid,
      &HeaderInfo {
        runner: Some(&runner),
        updates: true,
        tabs: &[],
        active: 0,
        moving: false,
        version: "0.10.1",
        client_version: "0.9.6",
        hover: None,
        held: None,
      },
      &Theme::dark(),
    );
    let row = row_text(&grid);
    assert!(row.starts_with(" ≡ dekit  host   "), "{row:?}");
    let versions = " client v0.9.6 ≠ v0.10.1 ";
    assert!(row.ends_with(versions), "{row:?}");
    let width = versions.width() as u16;
    assert_eq!(hits.version, Some(Rect::new(70 - width, 0, width, 1)));
  }

  #[test]
  fn without_a_runner_only_the_logo_is_clickable() {
    let mut grid = grid(20);
    let hits = render_header(
      grid.area(),
      &mut grid,
      &app_info(None, None),
      &Theme::dark(),
    );
    assert_eq!(row_text(&grid), " ≡ dekit    v0.10.1 ");
    assert_eq!(hits.logo, Some(Rect::new(0, 0, 9, 1)));
    assert_eq!((hits.runner, hits.version), (None, None));
  }
}
