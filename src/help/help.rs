//! The `dekit help` subcommand.

use std::io::Write;

use anyhow::anyhow;

use crate::dekit::output::{CliError, Output, suggest_closest};

use super::ir::{Block, DocsIr, Topic};
use super::{layout, markdown, term};

pub fn run(words: &[String], out: &Output) -> anyhow::Result<()> {
  let docs = super::load().map_err(|errors| {
    anyhow!(
      "the embedded docs failed to compile:\n{}",
      super::error::join(&errors)
    )
  })?;
  let query = words.join(" ");
  let query = query.trim();

  if query.is_empty() {
    if out.json {
      return out.emit_json(&docs.export());
    }
    return show(
      out,
      || markdown::index(&docs),
      |width| layout::index(&docs, width),
    );
  }

  let Some(topic) = resolve(&docs, query) else {
    let mut err = CliError::new(format!("no help topic `{query}`"));
    let hits = search(&docs, query);
    if !hits.is_empty() {
      let mut list = String::from("matching topics:");
      for topic in hits.iter().take(6) {
        list.push_str(&format!("\n  {:<28} {}", topic.id, topic.title));
      }
      err = err.with_hint(list);
    } else {
      let names = names(&docs);
      let candidates: Vec<&str> =
        names.iter().map(|(name, _)| name.as_str()).collect();
      let close = suggest_closest(query, candidates, 4);
      if let Some(hint) = crate::dekit::output::did_you_mean_hint(&close) {
        err = err.with_hint(hint);
      }
    }
    err = err.with_hint("run `dekit help` for the topic index");
    return Err(err.into());
  };
  if out.json {
    return out.emit_json(topic);
  }
  show(
    out,
    || markdown::topic(topic, &docs),
    |width| layout::topic(topic, &docs, width),
  )
}

/// A query is a command (`up`, `runner stop`), a topic id, an alias or
/// record tag, a unique last path segment, or a title.
pub fn resolve<'a>(docs: &'a DocsIr, query: &str) -> Option<&'a Topic> {
  if let Some(target) = docs.tags.get(query) {
    return docs.topic(&target.topic);
  }
  let query = query.split_once('#').map(|(head, _)| head).unwrap_or(query);
  let as_cli = format!("dekit {query}");
  docs
    .topics
    .iter()
    .find(|t| {
      t.cli.as_deref() == Some(&as_cli) || t.cli.as_deref() == Some(query)
    })
    .or_else(|| docs.topic(query))
    .or_else(|| {
      docs
        .tags
        .get(query)
        .and_then(|target| docs.topic(&target.topic))
    })
    .or_else(|| {
      let mut matches = docs.topics.iter().filter(|t| last_segment(t) == query);
      match (matches.next(), matches.next()) {
        (Some(topic), None) => Some(topic),
        _ => None,
      }
    })
    .or_else(|| {
      docs
        .topics
        .iter()
        .find(|t| t.title.eq_ignore_ascii_case(query))
    })
}

/// The names that open the visible topics, each with its topic: commands
/// (`up`, `runner stop`), ids, and last path segments. A name is kept only
/// if `resolve` opens its topic with it, so what suggests topics (typos,
/// completion) offers only names that work.
pub fn names(docs: &DocsIr) -> Vec<(String, &Topic)> {
  let mut seen = std::collections::HashSet::new();
  let mut names = Vec::new();
  for topic in docs.topics.iter().filter(|t| !t.hidden) {
    let cmd = topic.cli.as_deref().and_then(|c| c.strip_prefix("dekit "));
    let seg = last_segment(topic);
    for name in [cmd, Some(seg), Some(topic.id.as_str())]
      .into_iter()
      .flatten()
    {
      let opens = resolve(docs, name).is_some_and(|t| t.id == topic.id);
      if opens && seen.insert(name.to_string()) {
        names.push((name.to_string(), topic));
      }
    }
  }
  names
}

fn last_segment(topic: &Topic) -> &str {
  topic.id.rsplit('/').next().unwrap_or(&topic.id)
}

/// Visible topics whose id, title, tags, headings, command, or record
/// keys mention the query.
pub fn search<'a>(docs: &'a DocsIr, query: &str) -> Vec<&'a Topic> {
  let needle = query.to_lowercase();
  docs
    .topics
    .iter()
    .filter(|t| !t.hidden)
    .filter(|t| {
      t.id.contains(&needle)
        || t.title.to_lowercase().contains(&needle)
        || t.tags.iter().any(|tag| tag.contains(&needle))
        || t
          .headings
          .iter()
          .any(|h| h.text.to_lowercase().contains(&needle))
        || t.cli.as_deref().is_some_and(|cli| cli.contains(&needle))
        || record_keys(&t.blocks)
          .any(|key| key.to_lowercase().contains(&needle))
    })
    .collect()
}

fn record_keys(blocks: &[Block]) -> impl Iterator<Item = &str> {
  blocks
    .iter()
    .flat_map(|block| -> Box<dyn Iterator<Item = &str>> {
      match block {
        Block::Commands { items } => {
          Box::new(items.iter().map(|c| c.cmd.as_str()))
        }
        Block::Fields { items, .. } => {
          Box::new(items.iter().map(|f| f.key.as_str()))
        }
        Block::Callout { blocks, .. } => Box::new(record_keys(blocks)),
        Block::Heading { .. }
        | Block::Paragraph { .. }
        | Block::Code { .. }
        | Block::List { .. }
        | Block::Footnote { .. }
        | Block::Image { .. } => Box::new(std::iter::empty()),
      }
    })
}

/// Markdown when piped; styled, wrapped, and paged on a terminal.
fn show(
  out: &Output,
  as_markdown: impl FnOnce() -> String,
  as_lines: impl FnOnce(usize) -> Vec<layout::Line>,
) -> anyhow::Result<()> {
  if !out.stdout.is_tty {
    return out.write_stdout(&as_markdown());
  }
  let width = terminal_width().unwrap_or(80).min(layout::MAX_WIDTH);
  let text = term::render(&as_lines(width), out.stdout.color);
  page(out, &text)
}

/// Writes through `$PAGER` (default `less`). `LESS=FRX` when unset, as
/// git does, so one screen prints without waiting for `q`.
fn page(out: &Output, text: &str) -> anyhow::Result<()> {
  let pager = std::env::var("PAGER").unwrap_or_else(|_| "less".to_string());
  let mut parts = pager.split_whitespace();
  let program = parts.next().unwrap_or("");
  if program.is_empty() || program == "cat" {
    return out.write_stdout(text);
  }
  let mut command = std::process::Command::new(program);
  command.args(parts).stdin(std::process::Stdio::piped());
  if std::env::var_os("LESS").is_none() {
    command.env("LESS", "FRX");
  }
  let mut child = match command.spawn() {
    Ok(child) => child,
    Err(_) => {
      return out.write_stdout(text);
    }
  };
  if let Some(mut stdin) = child.stdin.take() {
    // The pager may quit before reading everything; that is not an error.
    let _ = stdin.write_all(text.as_bytes());
  }
  child.wait()?;
  Ok(())
}

#[cfg(unix)]
fn terminal_width() -> Option<usize> {
  let size = rustix::termios::tcgetwinsize(std::io::stdout()).ok()?;
  (size.ws_col > 0).then_some(size.ws_col as usize)
}

#[cfg(windows)]
fn terminal_width() -> Option<usize> {
  use std::os::windows::io::AsRawHandle;

  use ::windows::Win32::{
    Foundation::HANDLE,
    System::Console::{CONSOLE_SCREEN_BUFFER_INFO, GetConsoleScreenBufferInfo},
  };

  let mut info: CONSOLE_SCREEN_BUFFER_INFO = Default::default();
  unsafe {
    GetConsoleScreenBufferInfo(
      HANDLE(std::io::stdout().as_raw_handle()),
      &mut info,
    )
    .ok()?;
  }
  let width = info.srWindow.Right - info.srWindow.Left + 1;
  (width > 0).then_some(width as usize)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn every_name_opens_its_topic() {
    let docs = crate::help::load().expect("docs compile");
    let names = names(&docs);
    assert!(names.iter().any(|(name, _)| name == "runner stop"));
    for (name, topic) in names {
      let opened = resolve(&docs, &name).map(|t| t.id.as_str());
      assert_eq!(opened, Some(topic.id.as_str()), "`dekit help {name}`");
    }
  }
}
