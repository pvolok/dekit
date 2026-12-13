//! Edits the entries under `tasks:` of a dekit.yaml as whole pieces of
//! text: one is added, removed, moved, or has its key changed, and what is
//! in it stays byte for byte, but for the names of renamed tasks in `deps`.
//! A setting in one is replaced only where it is plain: a line of its own,
//! with a value that is all there and no comment.
//!
//! Where an entry starts is told by its indent alone. What that gets wrong
//! never gets out: each edit is made on the parsed file too, and the text
//! must read back as the same.

use std::collections::{HashMap, HashSet};

use serde_yaml::{Mapping, Value};

use crate::config::js::has_tag;
use crate::spec::{flow::flow, join_argv};

/// The file in pieces. Put together in order, they are its text.
#[derive(Clone)]
pub struct TasksText {
  /// Up to `tasks:`, and that line.
  head: String,
  items: Vec<Item>,
  tail: String,
  /// The whole file as it read before the edits.
  root: Mapping,
  indent: usize,
  crlf: bool,
}

#[derive(Clone)]
struct Item {
  /// Blank lines and comments that are not the entry's own.
  gap: String,
  /// The comments right above the entry, and the entry.
  text: String,
  key: String,
  value: Value,
}

const INLINE: &str = "its `tasks` are not written one per line";

impl TasksText {
  pub fn parse(text: &str) -> Result<TasksText, String> {
    let value: Value =
      serde_yaml::from_str(text).map_err(|err| err.to_string())?;
    let root = match value {
      Value::Null => Mapping::new(),
      Value::Mapping(root) => root,
      _ => return Err("it is not a mapping".to_string()),
    };
    let crlf = text.contains("\r\n");
    let mut file = TasksText {
      head: String::new(),
      items: Vec::new(),
      tail: String::new(),
      indent: 2,
      crlf,
      root,
    };
    let mut lines: Vec<String> =
      text.split_inclusive('\n').map(String::from).collect();
    if let Some(last) = lines.last_mut()
      && !last.ends_with('\n')
    {
      last.push_str(file.eol());
    }
    let Some(tasks) = file.root.get("tasks") else {
      if !lines.last().is_none_or(|line| is_blank(line)) {
        lines.push(file.eol().to_string());
      }
      file.head = format!("{}tasks:{}", lines.concat(), file.eol());
      return Ok(file);
    };
    let entries: Vec<(String, Value)> = match tasks {
      Value::Null => Vec::new(),
      Value::Mapping(tasks) => tasks
        .iter()
        .map(|(key, value)| Some((key.as_str()?.to_string(), value.clone())))
        .collect::<Option<_>>()
        .ok_or("a task's name is not text")?,
      _ => return Err("its `tasks` are computed".to_string()),
    };
    let at = lines.iter().position(|line| line.starts_with("tasks:"));
    let at = at.ok_or(INLINE)?;
    let after = lines[at]["tasks:".len()..].trim();
    if after == "{}" {
      lines[at] = format!("tasks:{}", file.eol());
    } else if !after.is_empty() && !after.starts_with('#') {
      return Err(INLINE.to_string());
    }
    file.head = lines[..=at].concat();
    let rest = &lines[at + 1..];
    // Up to the next key of the file.
    let end = rest.iter().position(|line| {
      indent(line) == 0 && !is_blank(line) && !is_comment(line)
    });
    let (body, tail) = rest.split_at(end.unwrap_or(rest.len()));

    let first = body.iter().find(|l| !is_blank(l) && !is_comment(l));
    file.indent = first.map_or(2, |line| indent(line));
    let of_entry = |line: &String| {
      indent(line) == file.indent && !is_blank(line) && !is_comment(line)
    };
    let starts: Vec<usize> =
      (0..body.len()).filter(|i| of_entry(&body[*i])).collect();
    let inline = first.is_some_and(|line| line.trim_start().starts_with('{'));
    if inline || starts.len() != entries.len() {
      return Err(INLINE.to_string());
    }
    // Where the text of each ends and begins, its comments with it.
    let begins = starts.iter().map(|start| {
      let own =
        |line: &&String| is_comment(line) && indent(line) == file.indent;
      start - body[..*start].iter().rev().take_while(own).count()
    });
    let mut begins: Vec<usize> = begins.collect();
    begins.push(body.len());
    let mut done = 0;
    for (i, (key, value)) in entries.into_iter().enumerate() {
      let outside = |line: &&String| {
        is_blank(line) || is_comment(line) && indent(line) <= file.indent
      };
      let text = &body[begins[i]..begins[i + 1]];
      let len = text.len() - text.iter().rev().take_while(outside).count();
      file.items.push(Item {
        gap: body[done..begins[i]].concat(),
        text: text[..len].concat(),
        key,
        value,
      });
      done = begins[i] + len;
    }
    file.tail = body[done..].concat() + &tail.concat();
    Ok(file)
  }

  fn eol(&self) -> &'static str {
    if self.crlf { "\r\n" } else { "\n" }
  }

  fn find(&self, key: &str) -> Result<usize, String> {
    let at = self.items.iter().position(|item| item.key == key);
    at.ok_or_else(|| format!("it has no '{key}'"))
  }

  pub fn keys(&self) -> impl DoubleEndedIterator<Item = &str> {
    self.items.iter().map(|item| item.key.as_str())
  }

  /// Gives entries other keys, all at once, and names them so in the
  /// `deps` of the others.
  pub fn rename(
    &mut self,
    names: &HashMap<String, String>,
  ) -> Result<(), String> {
    if let Some(gone) = names.keys().find(|from| self.find(from).is_err()) {
      return Err(format!("it has no '{gone}'"));
    }
    for item in &mut self.items {
      if let Some(to) = names.get(&item.key) {
        item.rename(to)?;
      }
    }
    let mut keys = HashSet::new();
    if let Some(twice) = self.keys().find(|key| !keys.insert(*key)) {
      return Err(format!("it has a '{twice}' already"));
    }
    for item in &mut self.items {
      item.rename_deps(names)?;
    }
    Ok(())
  }

  /// Whether the `deps` of an entry have this name written out.
  pub fn names_dep(&self, key: &str, dep: &str) -> bool {
    let item = self.items.iter().find(|item| item.key == key);
    let deps = item.and_then(|item| item.value.get("deps")?.as_sequence());
    let mut names = deps.into_iter().flatten().filter_map(Value::as_str);
    names.any(|name| name.strip_prefix('/').unwrap_or(name) == dep)
  }

  pub fn remove(&mut self, key: &str) -> Result<(), String> {
    let at = self.find(key)?;
    self.take(at);
    Ok(())
  }

  /// Adds an entry right after the first of `after` the file has, or
  /// before all others. `text` is its lines, from no indent.
  pub fn add<'a>(
    &mut self,
    key: &str,
    value: Value,
    text: &str,
    after: impl IntoIterator<Item = &'a str>,
  ) -> Result<(), String> {
    if self.find(key).is_ok() {
      return Err(format!("it has a '{key}' already"));
    }
    let pad = " ".repeat(self.indent);
    let lines = text
      .lines()
      .map(|line| format!("{pad}{line}{}", self.eol()));
    let item = Item {
      gap: String::new(),
      text: lines.collect(),
      key: key.to_string(),
      value,
    };
    let after = after.into_iter().find_map(|key| self.find(key).ok());
    self.insert(after.map_or(0, |at| at + 1), item, self.spaced());
    Ok(())
  }

  /// Sets these settings of an entry, or takes out those with no value,
  /// and sets these variables in its `env`.
  pub fn set(
    &mut self,
    key: &str,
    settings: &[(String, Option<Value>)],
    env: &[(String, Value)],
  ) -> Result<(), String> {
    let (at, eol) = (self.find(key)?, self.eol());
    self.items[at].set(settings, env, eol)
  }

  /// Lists the entries by `place`, moving as few as can be. One with no
  /// place stays with the one before it.
  pub fn order(&mut self, place: impl Fn(&str) -> Option<usize>) {
    let mut last = 0;
    let mut order: Vec<(usize, usize)> = Vec::new();
    for (i, item) in self.items.iter().enumerate() {
      last = place(&item.key).map_or(last, |place| place + 1);
      order.push((last, i));
    }
    order.sort();
    let order: Vec<usize> = order.into_iter().map(|(_, i)| i).collect();
    let stay = longest_rising(&order);
    if stay.len() == order.len() {
      return;
    }
    let spaced = self.spaced();
    let keys: Vec<String> = self.keys().map(String::from).collect();
    let mut moving = HashMap::new();
    for i in (0..keys.len()).rev().filter(|i| !stay.contains(i)) {
      moving.insert(i, self.take(i));
    }
    for (at, i) in order.into_iter().enumerate() {
      if let Some(item) = moving.remove(&i) {
        self.insert(at, item, spaced);
      }
    }
  }

  /// The text with the edits, which reads as they say.
  pub fn finish(self) -> Result<String, String> {
    let mut text = self.head.clone();
    if self.items.is_empty() {
      text.truncate(text.rfind("tasks:").unwrap_or(0));
      text.push_str("tasks: {}");
      text.push_str(self.eol());
    }
    for item in &self.items {
      text.push_str(&item.gap);
      text.push_str(&item.text);
    }
    text.push_str(&self.tail);

    let read: Option<Mapping> = serde_yaml::from_str(&text).ok();
    let same = read.is_some_and(|mut read| {
      let mut root = self.root;
      root.remove("tasks");
      let tasks = read.remove("tasks");
      let tasks = tasks.as_ref().and_then(Value::as_mapping);
      let wanted = self.items.iter().map(|item| (&item.key, &item.value));
      read == root
        && tasks.is_some_and(|tasks| {
          let has = tasks.iter().map(|(key, value)| (key.as_str(), value));
          has.eq(wanted.map(|(key, value)| (Some(key.as_str()), value)))
        })
    });
    match same {
      true => Ok(text),
      false => Err("it is written in a way dekit can't edit".to_string()),
    }
  }

  /// Whether most entries have a blank line between them.
  fn spaced(&self) -> bool {
    let gaps = self.items.iter().skip(1);
    let blank = gaps.filter(|item| !item.gap.is_empty()).count();
    blank * 2 > self.items.len().saturating_sub(1)
  }

  /// Takes an entry out, and the blank line there was for it.
  fn take(&mut self, at: usize) -> Item {
    let item = self.items.remove(at);
    let last = at == self.items.len();
    let next = match self.items.get_mut(at) {
      Some(next) => &mut next.gap,
      None => &mut self.tail,
    };
    let mut gap = item.gap.clone();
    if gap.trim().is_empty() && (last && next.is_empty()) {
      gap.clear();
    }
    let blank_above = match gap.lines().last() {
      Some(line) => is_blank(line),
      None => at == 0,
    };
    if blank_above && next.lines().next().is_some_and(is_blank) {
      let line = next.find('\n').map_or(next.len(), |at| at + 1);
      next.drain(..line);
    }
    next.insert_str(0, &gap);
    item
  }

  fn insert(&mut self, at: usize, mut item: Item, spaced: bool) {
    let blank = if spaced { self.eol() } else { "" }.to_string();
    item.gap = match self.items.get_mut(at) {
      Some(next) if at == 0 => std::mem::replace(&mut next.gap, blank),
      _ if at == 0 => String::new(),
      _ => blank,
    };
    self.items.insert(at, item);
  }
}

impl Item {
  fn rename(&mut self, to: &str) -> Result<(), String> {
    let mut at = 0;
    for line in self.text.split_inclusive('\n') {
      at += indent(line);
      if !is_comment(line) {
        break;
      }
      at += line.len() - indent(line);
    }
    let key = &self.key;
    let written = [key.clone(), format!("\"{key}\""), format!("'{key}'")];
    let line = &self.text[at..];
    let written = written.iter().find(|written| {
      let rest = line.strip_prefix(written.as_str());
      rest.is_some_and(|rest| rest.trim_start_matches(' ').starts_with(':'))
    });
    let written = written
      .ok_or_else(|| format!("the key '{key}' is written in an odd way"))?;
    let new = flow(&to.into());
    self.text.replace_range(at..at + written.len(), &new);
    self.key = to.to_string();
    Ok(())
  }

  fn set(
    &mut self,
    settings: &[(String, Option<Value>)],
    env: &[(String, Value)],
    eol: &str,
  ) -> Result<(), String> {
    let Value::Mapping(mut values) = self.value.clone() else {
      return Err("it is not written one setting per line".to_string());
    };
    let mut lines: Vec<String> =
      self.text.split_inclusive('\n').map(String::from).collect();
    let first = lines.iter().position(|line| is_content(line)).unwrap_or(0);
    let inside = lines.iter().skip(first + 1).find(|line| is_content(line));
    let pad = match inside {
      Some(line) if lines[first].trim_end().ends_with(':') => indent(line),
      _ => return Err("it is not written one setting per line".to_string()),
    };

    for (name, to) in settings {
      let was = values.get(name.as_str()).cloned();
      let to = to.as_ref().map(|to| as_words(was.as_ref(), to));
      match (&was, &to) {
        (None, None) => continue,
        (None, Some(to)) => lines.push(line(pad, name, to, eol)),
        (Some(was), to) => {
          let at = plain_line(&lines, pad, name, was)?;
          match to {
            Some(to) => lines[at] = line(pad, name, to, eol),
            None => {
              lines.remove(at);
            }
          }
        }
      }
      match to {
        Some(to) => values.insert(name.as_str().into(), to),
        None => values.remove(name.as_str()),
      };
    }

    if !env.is_empty() {
      let vars = set_env(&mut lines, pad, values.get("env"), env, eol)?;
      values.insert("env".into(), vars);
    }

    let text = lines.concat();
    let value = Value::Mapping(values);
    let wanted =
      Mapping::from_iter([(Value::from(self.key.as_str()), value.clone())]);
    // On its own, so one with an alias in it is not for dekit to edit.
    if serde_yaml::from_str::<Mapping>(&text).ok() != Some(wanted) {
      return Err("it is written in a way dekit can't edit".to_string());
    }
    self.text = text;
    self.value = value;
    Ok(())
  }

  /// Names renamed tasks so in `deps`, if those are plain names. Others
  /// are not seen here: what they give is checked once the file is loaded.
  fn rename_deps(
    &mut self,
    names: &HashMap<String, String>,
  ) -> Result<(), String> {
    // Each name with what it becomes; one can be from the root, as `/db`.
    let renamed = |dep: &str| {
      let (slash, name) = match dep.strip_prefix('/') {
        Some(name) => ("/", name),
        None => ("", dep),
      };
      names.get(name).map(|to| format!("{slash}{to}"))
    };
    let mut value = self.value.clone();
    let Some(Value::Sequence(deps)) = value.get_mut("deps") else {
      return Ok(());
    };
    let mut edits: Vec<(String, Option<String>)> = Vec::new();
    for dep in deps {
      if let Value::String(dep) = dep {
        let to = renamed(dep);
        edits.push((dep.clone(), to.clone()));
        *dep = to.unwrap_or(std::mem::take(dep));
      }
    }
    if edits.iter().all(|(_, to)| to.is_none()) {
      return Ok(());
    }
    let wanted =
      Mapping::from_iter([(Value::from(self.key.as_str()), value.clone())]);
    // `deps` can be in a command too: the one that reads back right is it.
    let texts = self.text.match_indices("deps");
    let mut texts = texts.filter_map(|(at, _)| {
      let mut text = self.text.clone();
      let mut at = at + "deps".len();
      for (dep, to) in &edits {
        let (found, quoted) = find_name(&text, at, dep)?;
        at = found + dep.len();
        if let Some(to) = to {
          let new = if quoted {
            to.clone()
          } else {
            flow(&to.as_str().into())
          };
          text.replace_range(found..at, &new);
          at = found + new.len();
        }
      }
      let read = serde_yaml::from_str::<Mapping>(&text);
      read.is_ok_and(|read| read == wanted).then_some(text)
    });
    let text = texts.next().ok_or_else(|| {
      format!("the deps of '{}' are written in an odd way", self.key)
    })?;
    self.text = text;
    self.value = value;
    Ok(())
  }
}

/// Sets variables in the lines of an entry, its settings `pad` in; returns
/// what its `env` is then.
fn set_env(
  lines: &mut Vec<String>,
  pad: usize,
  was: Option<&Value>,
  env: &[(String, Value)],
  eol: &str,
) -> Result<Value, String> {
  let vars = match was {
    None => Mapping::new(),
    Some(Value::Mapping(vars)) => vars.clone(),
    Some(_) => return Err(not_plain("env")),
  };
  let mut merged = vars.clone();
  merged.extend(env.iter().map(|(k, v)| (k.as_str().into(), v.clone())));
  let merged = Value::Mapping(merged);
  let Some(was) = was else {
    lines.push(format!("{}env:{eol}", " ".repeat(pad)));
    lines.extend(env.iter().map(|(name, to)| line(pad + 2, name, to, eol)));
    return Ok(merged);
  };
  if let Ok(at) = plain_line(lines, pad, "env", was) {
    lines[at] = line(pad, "env", &merged, eol);
    return Ok(merged);
  }

  let mut heads = lines.iter();
  let head = heads.position(|l| indent(l) == pad && l.trim() == "env:");
  let start = head.ok_or_else(|| not_plain("env"))? + 1;
  let block = lines[start..].iter();
  let block = block.take_while(|l| !is_content(l) || indent(l) > pad);
  let mut block = block.enumerate().filter(|(_, l)| is_content(l));
  let (first, var) = block.next().ok_or_else(|| not_plain("env"))?;
  let inner = indent(var);
  // One past the last variable.
  let mut end = start + block.last().map_or(first, |(last, _)| last) + 1;
  for (name, to) in env {
    let text = line(inner, name, to, eol);
    match vars.get(name.as_str()) {
      Some(was) => {
        let at = plain_line(&lines[start..end], inner, name, was)?;
        lines[start + at] = text;
      }
      None => {
        lines.insert(end, text);
        end += 1;
      }
    }
  }
  Ok(merged)
}

/// A setting or a variable on its line.
fn line(pad: usize, name: &str, value: &Value, eol: &str) -> String {
  let name = flow(&name.into());
  format!("{}{name}: {}{eol}", " ".repeat(pad), on_line(value))
}

fn is_content(line: &str) -> bool {
  !is_blank(line) && !is_comment(line)
}

fn not_plain(name: &str) -> String {
  format!("`{name}` is not a plain value on one line")
}

/// The line, `pad` in, that has all of a setting: its name and this value,
/// with no comment, and nothing computed.
fn plain_line(
  lines: &[String],
  pad: usize,
  name: &str,
  value: &Value,
) -> Result<usize, String> {
  let wanted = Mapping::from_iter([(Value::from(name), value.clone())]);
  let at = lines.iter().position(|line| {
    indent(line) == pad
      && !line.contains(" #")
      && serde_yaml::from_str::<Mapping>(line).is_ok_and(|read| read == wanted)
  });
  let at = at.filter(|_| !has_tag(value));
  at.ok_or_else(|| not_plain(name))
}

/// The value as it is written after its name: words without quotes, where
/// those read back the same.
fn on_line(value: &Value) -> String {
  let plain = value.as_str().filter(|text| {
    let read = serde_yaml::from_str::<Mapping>(&format!("k: {text}"));
    let wanted = Mapping::from_iter([("k".into(), value.clone())]);
    text.contains(' ') && read.is_ok_and(|read| read == wanted)
  });
  plain.map_or_else(|| flow(value), String::from)
}

/// A command written as words stays so, if none of them needs quoting.
fn as_words(was: Option<&Value>, to: &Value) -> Value {
  let words = match (was, to) {
    (Some(Value::String(_)), Value::Sequence(words)) => words,
    _ => return to.clone(),
  };
  let words = words.iter().map(|word| word.as_str().map(String::from));
  let words: Option<Vec<String>> = words.collect();
  let line = words.map(|words| (join_argv(&words), words.join(" ")));
  match line {
    Some((line, plain)) if line == plain => line.into(),
    _ => to.clone(),
  }
}

/// Where the name is in the text, from `at` on, as a whole value, and
/// whether it is in quotes.
fn find_name(text: &str, at: usize, name: &str) -> Option<(usize, bool)> {
  text[at..].match_indices(name).find_map(|(found, _)| {
    let found = at + found;
    let before = text[..found].chars().next_back()?;
    let after = text[found + name.len()..].chars().next();
    let quote = |c| matches!(c, '"' | '\'');
    let starts = matches!(before, ' ' | '[' | ',') || quote(before);
    let ends = after
      .is_none_or(|c| matches!(c, ' ' | ']' | ',' | '\r' | '\n') || quote(c));
    (starts && ends).then_some((found, quote(before)))
  })
}

/// The longest run of rising numbers in `order`, gaps allowed.
fn longest_rising(order: &[usize]) -> HashSet<usize> {
  // For each, the longest that ends with it, and the one before it there.
  let mut best: Vec<(usize, Option<usize>)> = Vec::new();
  for (i, n) in order.iter().enumerate() {
    let before = (0..i).filter(|j| order[*j] < *n);
    // Of equals the first, so that the same order gives the same moves.
    let before = before.rev().max_by_key(|j| best[*j].0);
    best.push((before.map_or(1, |j| best[j].0 + 1), before));
  }
  let mut at = (0..order.len()).rev().max_by_key(|i| best[*i].0);
  let mut run = HashSet::new();
  while let Some(i) = at {
    run.insert(order[i]);
    at = best[i].1;
  }
  run
}

fn indent(line: &str) -> usize {
  line.len() - line.trim_start_matches(' ').len()
}

fn is_blank(line: &str) -> bool {
  line.trim().is_empty()
}

fn is_comment(line: &str) -> bool {
  line.trim_start().starts_with('#')
}

#[cfg(test)]
mod tests {
  use super::*;

  const FILE: &str = "\
# The project.
defaults: {cwd: web}

tasks:
  # Data.

  # The database.
  db:
    cmd: |
      pg

      # not a comment
    # env: {}

  api: {cmd: run deps db, deps: [db, '/cache']} # main
  cache:
    cmd: redis
    deps:
      - \"db\"

  # UI.

  web/app:
    cmd: !js ctx.vars.x

# After.
on_idle: {command: down}
";

  fn file(text: &str) -> TasksText {
    TasksText::parse(text).unwrap()
  }

  fn names(names: &[(&str, &str)]) -> HashMap<String, String> {
    let names = names.iter();
    names.map(|(a, b)| (a.to_string(), b.to_string())).collect()
  }

  fn by<'a>(order: &'a [&'a str]) -> impl Fn(&str) -> Option<usize> + 'a {
    |key| order.iter().position(|at| *at == key)
  }

  #[test]
  fn an_unedited_file_is_the_same() {
    for text in [
      FILE,
      &FILE.replace('\n', "\r\n"),
      "tasks:\n    a: {cmd: x}\n    b: {cmd: x}\n",
      "tasks: {}\n",
    ] {
      assert_eq!(file(text).finish().unwrap(), text);
    }
  }

  #[test]
  fn a_renamed_task_is_so_in_the_deps_too() {
    let mut text = file(FILE);
    text
      .rename(&names(&[("db", "data/pg"), ("cache", "on")]))
      .unwrap();
    let want = FILE
      .replace("  db:\n", "  data/pg:\n")
      .replace("deps: [db, '/cache']", "deps: [data/pg, '/on']")
      .replace("  cache:\n", "  \"on\":\n")
      .replace("- \"db\"", "- \"data/pg\"");
    assert_eq!(text.finish().unwrap(), want);

    // Two that trade names.
    let mut text = file(
      "tasks:\n  a: {cmd: x, deps: [b]}\n  b: {cmd: y}\n  c: {deps: [a, b]}\n",
    );
    text.rename(&names(&[("a", "b"), ("b", "a")])).unwrap();
    assert_eq!(
      text.finish().unwrap(),
      "tasks:\n  b: {cmd: x, deps: [a]}\n  a: {cmd: y}\n  c: {deps: [b, a]}\n"
    );
    let taken = file(FILE).rename(&names(&[("db", "api")]));
    assert_eq!(taken.unwrap_err(), "it has a 'api' already");
  }

  #[test]
  fn a_removed_task_goes_with_its_comments() {
    let mut text = file(FILE);
    text.remove("db").unwrap();
    text.remove("web/app").unwrap();
    let text = text.finish().unwrap();
    assert!(text.contains("tasks:\n  # Data.\n\n  api:"), "{text}");
    assert!(text.contains("  # UI.\n\n# After.\n"), "{text}");
    assert!(!text.contains("The database"), "{text}");

    let mut text = file("tasks:\n  a: {cmd: x}\n\n  b: {cmd: x}\n");
    text.remove("b").unwrap();
    assert_eq!(text.clone().finish().unwrap(), "tasks:\n  a: {cmd: x}\n");
    text.remove("a").unwrap();
    assert_eq!(text.finish().unwrap(), "tasks: {}\n");
  }

  #[test]
  fn a_new_task_goes_after_the_one_before_it() {
    let value: Value = serde_yaml::from_str("{cmd: lint}").unwrap();
    let add = |text: &str, after: &[&str]| {
      let mut text = file(text);
      let after = after.iter().copied();
      text
        .add("lint", value.clone(), "lint:\n  cmd: lint\n", after)
        .unwrap();
      text.finish().unwrap()
    };
    let new = "  lint:\n    cmd: lint\n";
    for empty in ["", "tasks:\n", "tasks: {}\n"] {
      assert_eq!(add(empty, &[]), format!("tasks:\n{new}"));
    }
    assert_eq!(
      add("log: {}", &["x"]),
      format!("log: {{}}\n\ntasks:\n{new}")
    );
    let tight = "tasks:\n  a: {cmd: x}\n  b: {cmd: x}\n";
    assert_eq!(
      add(tight, &["gone", "a"]),
      tight.replace("  b:", &format!("{new}  b:"))
    );
    let spaced = "tasks:\n  a: {cmd: x}\n\n  b: {cmd: x}\n";
    assert_eq!(add(spaced, &["b"]), format!("{spaced}\n{new}"));
    assert_eq!(
      add(spaced, &[]),
      spaced.replace("  a:", &format!("{new}\n  a:"))
    );
  }

  #[test]
  fn only_what_is_out_of_order_moves() {
    let mut text = file(FILE);
    text.order(by(&["api", "cache", "web/app", "db"]));
    let keys: Vec<&str> = text.keys().collect();
    assert_eq!(keys, ["api", "cache", "web/app", "db"]);
    let text = text.finish().unwrap();
    assert!(
      text.contains("ctx.vars.x\n\n  # The database.\n  db:\n"),
      "{text}"
    );

    let text = "tasks:\n  a: {cmd: a}\n  b: {cmd: b}\n  c: {cmd: c}\n";
    let mut file = file(text);
    // `b` is not listed, and stays after `a`.
    file.order(by(&["c", "a"]));
    let keys: Vec<&str> = file.keys().collect();
    assert_eq!(keys, ["c", "a", "b"]);
    assert!(file.finish().is_ok());
  }

  #[test]
  fn a_plain_setting_is_replaced_where_it_is() {
    let text = "\
tasks:
  # Serves it.
  api: # main
    cmd: npm run dev
  web:
    cmd: npm run dev

    # Where.
    cwd: web
    tags: [a]
    env:
      A: a # first
      B: 2

      # Last.
      C: c
    deps:
      - db
  db:
    cmd: [pg, -D]
    env: {A: a}
";
    let some = |yaml: &str| Some(serde_yaml::from_str(yaml).unwrap());
    let mut edited = file(text);
    edited
      .set(
        "web",
        &[
          ("cmd".into(), some("[npm, run, build:all]")),
          ("cwd".into(), None),
          ("label".into(), some("The web")),
        ],
        &[
          ("B".into(), "3".into()),
          ("D".into(), Value::Null),
          ("C".into(), "x y".into()),
        ],
      )
      .unwrap();
    edited
      .set(
        "db",
        &[("cmd".into(), some("[pg, 'a b']"))],
        &[("B".into(), "b".into())],
      )
      .unwrap();
    let want = text
      .replace(
        "  web:\n    cmd: npm run dev\n",
        "  web:\n    cmd: npm run build:all\n",
      )
      .replace("    cwd: web\n", "")
      .replace("      B: 2\n", "      B: \"3\"\n")
      .replace("      C: c\n", "      C: x y\n      D: null\n")
      .replace("      - db\n", "      - db\n    label: The web\n")
      .replace("[pg, -D]", "[pg, \"a b\"]")
      .replace("{A: a}", "{A: a, B: b}");
    assert_eq!(edited.finish().unwrap(), want);

    let mut edited = file("tasks:\r\n  a:\r\n    cmd: x\r\n");
    edited.set("a", &[], &[("A".into(), "1".into())]).unwrap();
    assert_eq!(
      edited.finish().unwrap(),
      "tasks:\r\n  a:\r\n    cmd: x\r\n    env:\r\n      A: \"1\"\r\n"
    );
  }

  #[test]
  fn a_setting_that_is_not_plain_is_refused() {
    let set = |entry: &str| {
      let mut text = file(&format!("x: &x y\ntasks:\n  a:{entry}\n"));
      let cwd = ("cwd".to_string(), Some("new".into()));
      let env = ("A".to_string(), "new".into());
      let cwd = text.clone().set("a", &[cwd], &[]);
      (cwd.is_ok(), text.set("a", &[], &[env]).is_ok())
    };
    let cases = [
      (
        "\n    cmd: x\n    cwd: old\n    env:\n      A: a",
        (true, true),
      ),
      (
        "\n    cmd: x\n    cwd: old # why\n    env: {A: a} # why",
        (false, false),
      ),
      (
        "\n    cmd: x\n    cwd: !js x\n    env: {A: a, B: !js x}",
        (false, false),
      ),
      (
        "\n    cmd: x\n    cwd: *x\n    env: {A: *x}",
        (false, false),
      ),
      (
        "\n    cmd: x\n    cwd: |\n      old\n    env: !js x",
        (false, false),
      ),
      (
        "\n    cmd: x\n    cwd:\n      old\n    env:\n      A: !js x",
        (false, false),
      ),
      ("\n    cmd: x\n    env:\n      A: a # why", (true, false)),
      ("\n    cmd: x\n    env:", (true, false)),
      // An alias elsewhere in it: it can't be read alone.
      ("\n    cmd: *x", (false, false)),
      (" {cmd: x}", (false, false)),
      (" {cmd: x,\n    cwd: old}", (false, false)),
    ];
    for (entry, want) in cases {
      assert_eq!(set(entry), want, "{entry}");
    }
  }

  #[test]
  fn what_can_not_be_edited_is_refused() {
    for text in [
      "tasks: {a: {cmd: x}}\n",
      "{tasks: {a: {cmd: x}}}\n",
      "tasks: !js ctx.x\n",
      "tasks:\n  {a: {cmd: x},\n  b: {cmd: x}}\n",
    ] {
      assert!(TasksText::parse(text).is_err(), "{text}");
    }
    // An anchor used above where it is set by then.
    let mut text = file("tasks:\n  a: &a {cmd: x}\n  b: *a\n");
    text.order(by(&["b", "a"]));
    assert!(text.finish().is_err());
    // Deps that are not where they can be told from their names alone.
    let mut text = file(
      "tasks:\n  a: {cmd: x, tags: &d [b]}\n  b: {cmd: y}\n  c: {cmd: z, deps: *d}\n",
    );
    assert!(text.rename(&names(&[("b", "x")])).is_err());
  }
}
