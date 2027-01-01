use std::collections::HashMap;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::console::{
  state::State,
  task_tree::{Group, Node},
  theme::{BlockStyle, Theme},
  ui_tasks::progress_label,
};
use crate::kernel::task_path::TaskPath;
use crate::task::task_screen::COPY_BADGE;
use crate::term::{
  Frame, Grid, Palette,
  cell::{CellText, TextKind},
  grid::{Pos, Rect},
  style::{LinkId, Style, StyleId},
};

/// `shown` is the selected task's screen, once it is attached.
pub fn render_term(
  area: Rect,
  grid: &mut Grid,
  state: &State,
  shown: Option<&Frame>,
  theme: &Theme,
) {
  if area.width < 3 || area.height < 3 {
    return;
  }

  let active = state.tab().scope.is_term();
  let style = theme.block.panel(active);

  if state.tab().waiting.is_some() {
    style.draw(grid, area).title(" Connecting… ", style.title);
    return;
  }

  match state.tab().tasks.selected() {
    Some((_, Node::Task(_))) => (),
    Some((path, Node::Group(group))) => {
      return render_group(area, grid, &style, theme, path, group);
    }
    None => {
      style.draw(grid, area);
      return;
    }
  };

  let Some(frame) = shown else {
    style.draw(grid, area).title(" Terminal ", style.title);
    return;
  };

  let mut block = style.draw(grid, area);
  block.title(" Terminal ", style.title);
  let title = frame.title.as_ref();
  if let Some(progress) = frame.progress {
    let (text, color) = progress_label(progress, &theme.tasks);
    let pct_style = Style::default().bg(theme.block.bg.into()).fg(color.into());
    // Reserve room for "• {text} " so a long process title cannot clip it.
    let prog_w = text.len() as u16 + 3;
    let title_budget = block.title_width().saturating_sub(prog_w);
    if !title.is_empty() && title_budget >= 2 {
      let max_title = title_budget - 1;
      if title.width() <= max_title as usize {
        block.title(title, style.dim).title(" ", style.dim);
      } else {
        let clipped = truncate_width(title, max_title - 1);
        block.title(clipped, style.dim).title("… ", style.dim);
      }
    }
    block
      .title("\u{2022} ", style.dim)
      .title(&text, pct_style)
      .title(" ", style.dim);
  } else if !title.is_empty() {
    block.title(title, style.dim).title(" ", style.dim);
  }

  let inner = block.inner();
  render_frame(frame, inner, grid, &theme.palette);
  if let Some(copied) = &state.copied {
    // The badge ends at the screen's right edge, inside a wider pane.
    let width = inner.width.min(frame.size.width);
    let shown = Rect::new(inner.x, inner.y, width, inner.height);
    render_copied(copied.chars, shown, grid, &theme.palette);
  }

  if active {
    place_cursor(frame, inner, grid);
  }
}

/// Puts the grid's cursor where the frame's is, drawn over `area`, when
/// it shows there.
pub fn place_cursor(frame: &Frame, area: Rect, grid: &mut Grid) {
  if let Some(cursor) = frame.cursor
    && cursor.col < area.width
    && cursor.row < area.height
  {
    grid.cursor_pos = Some(Pos {
      col: area.x + cursor.col,
      row: area.y + cursor.row,
    });
    grid.cursor_style = frame.cursor_style;
  }
}

/// How many characters a copy took, in place of the COPY badge it ends:
/// the top-right corner of `area`, in the badge's colors. Nothing when it
/// does not fit.
fn render_copied(chars: usize, area: Rect, grid: &mut Grid, palette: &Palette) {
  let unit = if chars == 1 { "char" } else { "chars" };
  let text = format!(" copied {chars} {unit} to clipboard ");
  let width = text.width() as u16;
  if width > area.width || area.height == 0 {
    return;
  }
  let style = Style {
    fg: palette.fg(COPY_BADGE.fg).into(),
    bg: palette.bg(COPY_BADGE.bg).into(),
    ..COPY_BADGE
  };
  let at = Rect::new(area.right() - width, area.y, width, 1);
  grid.draw_text(at, &text, style);
}

/// In place of a terminal, what a group row stands for.
fn render_group(
  area: Rect,
  grid: &mut Grid,
  style: &BlockStyle,
  theme: &Theme,
  path: &TaskPath,
  group: &Group,
) {
  let inner = style
    .draw(grid, area)
    .title(&format!(" {} ", path.as_str()), style.title)
    .inner()
    .inner((0, 1));
  let mut lines = inner.rows();
  if let Some(mut line) = lines.next() {
    let noun = if group.len() == 1 { "task" } else { "tasks" };
    let summary = format!("{} {}, {} ready", group.len(), noun, group.ready);
    let area = line.take_left(summary.width() as u16);
    grid.draw_text(area, &summary, style.text);
    if group.failed > 0 {
      let failed = format!(", {} failed", group.failed);
      let attrs = Style {
        fg: theme.tasks.failed.into(),
        ..style.text
      };
      grid.draw_text(line, &failed, attrs);
    }
  }
  if let Some(line) = lines.nth(1) {
    grid.draw_text(
      line,
      "Start, stop, and restart act on every task in the group.",
      style.dim,
    );
  }
}

/// Copies a frame into `area` of the grid, the frame's default colors
/// resolved through `palette` so the console looks the same whatever
/// the terminal's own colors are. Cells are carried over whole: text,
/// style, and link.
pub fn render_frame(
  frame: &Frame,
  area: Rect,
  grid: &mut Grid,
  palette: &Palette,
) {
  // Styles, links and clusters are interned per grid: each of the
  // frame's is mapped once. Scalars, blanks and continuations carry over
  // as they are.
  let mut styles: Vec<Option<StyleId>> = vec![None; frame.tables.styles.len()];
  let mut links: HashMap<LinkId, LinkId> = HashMap::new();
  let mut graphemes: HashMap<u32, CellText> = HashMap::new();
  let rows = area.height.min(frame.size.height);
  let cols = area.width.min(frame.size.width);
  for row in 0..rows {
    let Some(src) = frame.row(row) else {
      break;
    };
    for col in 0..cols {
      let Some(cell) = src.get(col) else {
        break;
      };
      if cell.is_continuation() {
        continue;
      }
      let width = cell.width().max(1);
      let pos = Pos {
        col: area.x + col,
        row: area.y + row,
      };
      if col + width > cols {
        grid.write_cell(pos, CellText::EMPTY, StyleId::DEFAULT);
        continue;
      }
      let style = match styles.get(cell.style.0 as usize).copied().flatten() {
        Some(id) => id,
        None => {
          let source = frame.style(cell);
          let link = if source.link.is_none() {
            LinkId::NONE
          } else {
            *links.entry(source.link).or_insert_with(|| {
              frame
                .link(&source)
                .map_or(LinkId::NONE, |link| grid.intern_link(link.clone()))
            })
          };
          let id = grid.intern_style(Style {
            fg: palette.fg(source.fg).into(),
            bg: palette.bg(source.bg).into(),
            link,
            ..source
          });
          if let Some(slot) = styles.get_mut(cell.style.0 as usize) {
            *slot = Some(id);
          }
          id
        }
      };
      let text = match cell.text.kind() {
        TextKind::Grapheme(index) => {
          *graphemes.entry(index).or_insert_with(|| {
            grid.cell_text(frame.tables.graphemes.get(index), width as u8)
          })
        }
        // Placeholder cells belong to the frame's own image slots; its
        // placements come along below.
        TextKind::Image { .. } => CellText::EMPTY,
        _ => cell.text,
      };
      grid.write_cell(pos, text, style);
    }
  }
  // Images come along, cut to the area.
  let pane = Rect::new(area.x, area.y, cols, rows);
  for placement in &frame.placements {
    let Some(shown) = placement.clipped(pane, area.x, area.y) else {
      continue;
    };
    if let Some(image) = frame.images.get(&placement.key) {
      grid.add_image(image.clone());
      grid.put_placement(shown);
    }
  }
}

/// Prefix of `text` whose display width is at most `max_width` columns.
fn truncate_width(text: &str, max_width: u16) -> &str {
  let mut used = 0u16;
  let mut end = 0usize;
  for g in text.graphemes(true) {
    let w = u16::from(crate::term::unicode::cluster_width(g).max(1));
    if used + w > max_width {
      break;
    }
    used += w;
    end += g.len();
  }
  &text[..end]
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use super::*;
  use crate::console::{
    app::RunnerId, state::Scope, task_tree::TaskTree, task_view::TaskView,
  };
  use crate::kernel::task::{TaskId, TaskKind, TaskState};
  use crate::term::{Progress, Size};

  #[test]
  fn border_shows_dot_and_percent_after_title() {
    let mut tree = TaskTree::new();
    tree.add(
      TaskView {
        path: Arc::new(TaskPath::new("api").unwrap()),
        data: Arc::new(crate::console::task_view::TaskData {
          id: TaskId(1),
          runner: RunnerId(1),
          remote: TaskId(1),
          label: None,
          kind: TaskKind::Service,
          status: TaskState::Ready,
          wanted: true,
          live: true,
          spec: None,
          changes: None,
          base: None,
          origin: None,
          moved: false,
          attention: false,
          progress: None,
        }),
      },
      None,
    );
    let state = State {
      tabs: {
        let mut tabs = crate::console::tabs::Tabs::new(
          crate::console::tabs::Listing::One(RunnerId(1)),
        );
        tabs.current_mut().tasks = tree;
        tabs.current_mut().scope = Scope::Term;
        tabs
      },
      hide_keymap_window: true,
      pending: Default::default(),
      header: Default::default(),
      hover: None,
      toast: None,
      config_hits: Vec::new(),
      drag: None,
      copy: false,
      copied: None,
    };
    let theme = Theme::dark();

    let mut shown = Frame::empty(Size {
      width: 38,
      height: 4,
    });
    shown.title = Arc::from("build");
    shown.progress = Some(Progress::Normal(75));

    let mut grid = Grid::new(
      Size {
        width: 40,
        height: 6,
      },
      0,
    );
    render_term(grid.area(), &mut grid, &state, Some(&shown), &theme);
    let top = grid.row_text(0);
    assert!(top.contains("Terminal build • 75%"), "{top}");
    let pct_col = top.chars().take_while(|&c| c != '7').count() as u16;
    assert!(
      !grid
        .style_at(Pos {
          row: 0,
          col: pct_col
        })
        .unwrap()
        .blink()
    );

    shown.title = Arc::from("");
    shown.progress = Some(Progress::Indeterminate);
    let mut grid = Grid::new(
      Size {
        width: 40,
        height: 6,
      },
      0,
    );
    render_term(grid.area(), &mut grid, &state, Some(&shown), &theme);
    let top = grid.row_text(0);
    assert!(top.contains("Terminal • 0%"), "{top}");
    let pct_col = top.chars().take_while(|&c| c != '0').count() as u16;
    assert!(
      !grid
        .style_at(Pos {
          row: 0,
          col: pct_col
        })
        .unwrap()
        .blink()
    );

    // A very long title truncates with `…` so `• x%` remains visible.
    shown.title = Arc::from("very-long-process-title-that-would-overflow");
    shown.progress = Some(Progress::Normal(88));
    let mut grid = Grid::new(
      Size {
        width: 32,
        height: 6,
      },
      0,
    );
    render_term(grid.area(), &mut grid, &state, Some(&shown), &theme);
    let top = grid.row_text(0);
    assert!(top.contains("… • 88%"), "{top}");
  }

  #[test]
  fn copied_notice_sits_in_the_top_right_corner() {
    let palette = Theme::dark().palette;
    let mut grid = Grid::new(
      Size {
        width: 40,
        height: 4,
      },
      0,
    );
    render_copied(5, Rect::new(2, 1, 36, 3), &mut grid, &palette);
    // Ends at the area's right edge, column 38, on its first row.
    assert_eq!(
      grid.row_text(1),
      format!("{} copied 5 chars to clipboard", " ".repeat(9))
    );
    assert_eq!(grid.row_text(2), "");

    // Too narrow for the whole notice: none of it.
    let mut grid = Grid::new(
      Size {
        width: 20,
        height: 2,
      },
      0,
    );
    render_copied(5, Rect::new(0, 0, 20, 2), &mut grid, &palette);
    assert_eq!(grid.row_text(0), "");
  }
}
