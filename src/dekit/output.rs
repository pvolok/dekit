//! Shared CLI output, color policy, structured errors, aligned layouts, and
//! typo suggestions.

use std::fmt;
use std::io::{self, IsTerminal, Write};

use unicode_width::UnicodeWidthStr;

use crate::protocol::{RpcState, ctl::RpcError};

/// User-selected color behavior (`--color <auto|always|never>`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ColorMode {
  #[default]
  Auto,
  Always,
  Never,
}

impl ColorMode {
  pub fn parse(value: &str) -> Option<Self> {
    match value {
      "auto" => Some(ColorMode::Auto),
      "always" => Some(ColorMode::Always),
      "never" => Some(ColorMode::Never),
      _ => None,
    }
  }

  /// Resolves whether ANSI color should be emitted on a stream with the
  /// given TTY status, honoring `NO_COLOR`, `CLICOLOR_FORCE`, `FORCE_COLOR`,
  /// `CLICOLOR`, and `TERM=dumb`.
  pub fn enabled(self, is_tty: bool) -> bool {
    match self {
      ColorMode::Always => true,
      ColorMode::Never => false,
      ColorMode::Auto => {
        if let Some(override_on) = env_color_override() {
          return override_on;
        }
        is_tty
      }
    }
  }

  /// Hands this choice to a child process through the environment, which
  /// any program honoring `NO_COLOR`/`CLICOLOR_FORCE` reads, whatever
  /// flags it takes.
  pub fn pass_to(self, cmd: &mut std::process::Command) {
    match self {
      ColorMode::Auto => {}
      ColorMode::Always => {
        cmd.env_remove("NO_COLOR").env("CLICOLOR_FORCE", "1");
      }
      ColorMode::Never => {
        cmd.env("NO_COLOR", "1");
      }
    }
  }

  pub fn to_clap(self) -> clap::ColorChoice {
    match self {
      ColorMode::Auto => match env_color_override() {
        Some(true) => clap::ColorChoice::Always,
        Some(false) => clap::ColorChoice::Never,
        None => clap::ColorChoice::Auto,
      },
      ColorMode::Always => clap::ColorChoice::Always,
      ColorMode::Never => clap::ColorChoice::Never,
    }
  }
}

/// Environment overrides checked when `--color=auto`. The explicit ones
/// (`NO_COLOR`, then the forcing ones) win over the terminal's defaults
/// (`TERM=dumb`, `CLICOLOR=0`).
fn env_color_override() -> Option<bool> {
  if std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) {
    return Some(false);
  }
  for key in ["CLICOLOR_FORCE", "FORCE_COLOR"] {
    if std::env::var(key).is_ok_and(|v| !v.is_empty() && v != "0") {
      return Some(true);
    }
  }
  if std::env::var("TERM").is_ok_and(|term| term == "dumb") {
    return Some(false);
  }
  if std::env::var("CLICOLOR").is_ok_and(|v| v == "0") {
    return Some(false);
  }
  None
}

/// Whether the terminal/locale is expected to render Unicode glyphs cleanly.
pub fn unicode_enabled() -> bool {
  if std::env::var("TERM").is_ok_and(|term| term == "dumb") {
    return false;
  }
  #[cfg(unix)]
  {
    for key in ["LC_ALL", "LC_CTYPE", "LANG"] {
      if let Ok(val) = std::env::var(key)
        && !val.is_empty()
      {
        let lower = val.to_ascii_lowercase();
        return lower.contains("utf-8") || lower.contains("utf8");
      }
    }
    true
  }
  #[cfg(windows)]
  {
    std::env::var_os("WT_SESSION").is_some()
      || std::env::var_os("TERM_PROGRAM").is_some()
      || std::env::var_os("ConEmuPID").is_some()
      || std::env::var("TERM").is_ok_and(|t| t.contains("xterm"))
  }
}

/// Glyphs with clean ASCII fallbacks for non-UTF-8 terminals.
#[derive(Clone, Copy, Debug)]
pub struct Symbols {
  pub ok: &'static str,
  pub fail: &'static str,
  pub pending: &'static str,
  pub reorder: &'static str,
  pub arrow: &'static str,
  pub ellipsis: &'static str,
}

impl Symbols {
  pub const UNICODE: Self = Symbols {
    ok: "✓",
    fail: "✗",
    pending: "…",
    reorder: "↕",
    arrow: "→",
    ellipsis: "…",
  };

  pub const ASCII: Self = Symbols {
    ok: "+",
    fail: "x",
    pending: "...",
    reorder: "<>",
    arrow: "->",
    ellipsis: "...",
  };

  pub fn for_unicode(unicode: bool) -> Self {
    if unicode { Self::UNICODE } else { Self::ASCII }
  }
}

/// Styling context for one output stream (stdout or stderr).
#[derive(Clone, Copy, Debug)]
pub struct StreamStyle {
  pub color: bool,
  pub is_tty: bool,
  pub unicode: bool,
}

impl StreamStyle {
  pub fn new(mode: ColorMode, is_tty: bool, unicode: bool) -> Self {
    StreamStyle {
      color: mode.enabled(is_tty),
      is_tty,
      unicode,
    }
  }

  pub fn plain() -> Self {
    StreamStyle {
      color: false,
      is_tty: false,
      unicode: true,
    }
  }

  pub fn symbols(&self) -> Symbols {
    Symbols::for_unicode(self.unicode)
  }

  pub fn paint(&self, sgr: &str, text: &str) -> String {
    if self.color {
      format!("\x1b[{sgr}m{text}\x1b[0m")
    } else {
      text.to_string()
    }
  }

  pub fn bold(&self, text: &str) -> String {
    self.paint("1", text)
  }

  pub fn dim(&self, text: &str) -> String {
    self.paint("2", text)
  }

  pub fn red(&self, text: &str) -> String {
    self.paint("31", text)
  }

  pub fn green(&self, text: &str) -> String {
    self.paint("32", text)
  }

  pub fn yellow(&self, text: &str) -> String {
    self.paint("33", text)
  }

  pub fn blue(&self, text: &str) -> String {
    self.paint("34", text)
  }

  pub fn magenta(&self, text: &str) -> String {
    self.paint("35", text)
  }

  pub fn cyan(&self, text: &str) -> String {
    self.paint("36", text)
  }

  pub fn bold_red(&self, text: &str) -> String {
    self.paint("1;31", text)
  }

  pub fn bold_green(&self, text: &str) -> String {
    self.paint("1;32", text)
  }

  pub fn bold_yellow(&self, text: &str) -> String {
    self.paint("1;33", text)
  }

  pub fn bold_cyan(&self, text: &str) -> String {
    self.paint("1;36", text)
  }

  pub fn code(&self, text: &str) -> String {
    self.cyan(text)
  }

  /// Semantic color for a task state, aligned with the console theme.
  pub fn task_state(&self, state: &RpcState, text: &str) -> String {
    if !self.color {
      return text.to_string();
    }
    if state.reason.is_some() {
      return self.red(text);
    }
    match state.state.as_str() {
      "ready" => self.green(text),
      "done" => self.blue(text),
      "starting" | "running" | "stopping" | "restarting" => self.yellow(text),
      "backoff" => self.yellow(text),
      "exited" => {
        if state.exit_code == Some(0) && state.signal.is_none() {
          self.dim(text)
        } else {
          self.red(text)
        }
      }
      "idle" => match (state.wanted, state.live) {
        (true, true) => self.yellow(text),
        (true, false) => self.red(text),
        _ => self.dim(text),
      },
      _ => text.to_string(),
    }
  }

  /// Semantic color for a runner or project status token.
  pub fn runner_state(&self, status: &str) -> String {
    match status {
      "running" => self.green(status),
      "starting" => self.cyan(status),
      "stale" => self.yellow(status),
      "failed" => self.red(status),
      "stopped" | "absent" => self.dim(status),
      _ => status.to_string(),
    }
  }

  /// Semantic color for a diff/reload change mark (`+`, `-`, `~`, `↕`).
  pub fn change_mark(&self, mark: &str) -> String {
    match mark {
      "+" => self.green(mark),
      "-" => self.red(mark),
      "~" => self.yellow(mark),
      _ => self.cyan(mark),
    }
  }
}

/// CLI output configuration shared across commands.
#[derive(Clone, Copy, Debug)]
pub struct Output {
  pub json: bool,
  pub color_mode: ColorMode,
  pub stdout: StreamStyle,
  pub stderr: StreamStyle,
}

impl Output {
  pub fn new(color_mode: ColorMode, json: bool) -> Self {
    let unicode = unicode_enabled();
    Output {
      json,
      color_mode,
      stdout: StreamStyle::new(color_mode, io::stdout().is_terminal(), unicode),
      stderr: StreamStyle::new(color_mode, io::stderr().is_terminal(), unicode),
    }
  }

  /// Peeks raw argv for `--json` and `--color`, for output made where no
  /// parsed command line is at hand. A command reports with the `Output`
  /// built from what clap parsed instead.
  pub fn detect_from_env() -> Self {
    let args: Vec<String> = std::env::args_os()
      .skip(1)
      .map(|a| a.to_string_lossy().into_owned())
      .collect();
    Self::detect_from_args(&args)
  }

  pub fn detect_from_args(args: &[String]) -> Self {
    let mut json = false;
    let mut color = ColorMode::Auto;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
      if arg == "--" {
        break;
      }
      if arg == "--json" {
        json = true;
      } else if arg == "--color" {
        if let Some(val) = iter.next()
          && let Some(parsed) = ColorMode::parse(val)
        {
          color = parsed;
        }
      } else if let Some(val) = arg.strip_prefix("--color=")
        && let Some(parsed) = ColorMode::parse(val)
      {
        color = parsed;
      }
    }
    Output::new(color, json)
  }

  /// Writes to stdout, swallowing `BrokenPipe` cleanly so piping to `head`
  /// or `grep -q` exits without panicking.
  pub fn write_stdout(&self, text: &str) -> anyhow::Result<()> {
    let mut out = io::stdout().lock();
    match out.write_all(text.as_bytes()) {
      Ok(()) => Ok(()),
      Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
      Err(err) => Err(err.into()),
    }
  }

  pub fn writeln_stdout(&self, line: &str) -> anyhow::Result<()> {
    let mut out = io::stdout().lock();
    match writeln!(out, "{line}") {
      Ok(()) => Ok(()),
      Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
      Err(err) => Err(err.into()),
    }
  }

  pub fn writeln_stderr(&self, line: &str) {
    let mut err = io::stderr().lock();
    let _ = writeln!(err, "{line}");
  }

  /// Serializes a value as JSON to stdout: pretty-printed on a TTY, compact
  /// when piped.
  pub fn emit_json<T: serde::Serialize>(
    &self,
    value: &T,
  ) -> anyhow::Result<()> {
    let text = if self.stdout.is_tty {
      serde_json::to_string_pretty(value)?
    } else {
      serde_json::to_string(value)?
    };
    self.writeln_stdout(&text)
  }

  pub fn warning(&self, message: &str) {
    let label = self.stderr.bold_yellow("warning:");
    self.writeln_stderr(&format!("{label} {message}"));
  }

  pub fn error(&self, message: &str) {
    let label = self.stderr.bold_red("error:");
    self.writeln_stderr(&format!("{label} {message}"));
  }

  pub fn hint(&self, message: &str) {
    let label = self.stderr.bold_cyan("hint:");
    self.writeln_stderr(&format!("{label} {message}"));
  }

  /// Prints a top-level CLI error in text or JSON format and returns the
  /// process exit code to use.
  pub fn report_error(&self, err: &anyhow::Error) -> i32 {
    if let Some(cli_err) = err.downcast_ref::<CliError>() {
      if self.json {
        let mut obj = serde_json::Map::new();
        obj.insert("error".into(), cli_err.message.clone().into());
        if let Some(code) = &cli_err.code {
          obj.insert("code".into(), code.clone().into());
        }
        if !cli_err.hints.is_empty() {
          obj.insert("hints".into(), serde_json::json!(cli_err.hints));
        }
        self.writeln_stderr(&serde_json::Value::Object(obj).to_string());
      } else {
        self.error(&cli_err.message);
        for hint in &cli_err.hints {
          self.hint(hint);
        }
      }
      return cli_err.exit_code;
    }

    let message = format!("{err:#}");
    let code = err.downcast_ref::<RpcError>().map(|e| e.code.clone());
    let hints = auto_hints(&message, code.as_deref());

    if self.json {
      let mut obj = serde_json::Map::new();
      obj.insert("error".into(), message.into());
      if let Some(code) = code {
        obj.insert("code".into(), code.into());
      }
      if !hints.is_empty() {
        obj.insert("hints".into(), serde_json::json!(hints));
      }
      self.writeln_stderr(&serde_json::Value::Object(obj).to_string());
    } else {
      self.error(&message);
      for hint in &hints {
        self.hint(hint);
      }
    }
    1
  }
}

/// Derives helpful next-step hints from common error messages/codes so callers
/// get actionable guidance without every callsite duplicating hint strings.
fn auto_hints(message: &str, code: Option<&str>) -> Vec<String> {
  let mut hints = Vec::new();
  if message.contains("no project found above the current dir") {
    hints.push(
      "run inside a project directory, pass `-C <dir>`, or target `host::...`"
        .to_string(),
    );
  } else if message.contains("not running")
    && !message.contains("dekit up")
    && !message.contains("dekit runner start")
  {
    hints.push(
      "run `dekit up` to start the runner and its tasks, or `dekit runner start`"
        .to_string(),
    );
  }
  if code == Some("bad_target") {
    hints.push("run `dekit help targets` for the target syntax".to_string());
  }
  hints
}

/// A structured CLI error carrying optional machine error code, actionable
/// hints, and a custom exit code.
#[derive(Debug)]
pub struct CliError {
  pub message: String,
  pub code: Option<String>,
  pub hints: Vec<String>,
  pub exit_code: i32,
}

impl CliError {
  pub fn new(message: impl Into<String>) -> Self {
    CliError {
      message: message.into(),
      code: None,
      hints: Vec::new(),
      exit_code: 1,
    }
  }

  pub fn with_code(mut self, code: impl Into<String>) -> Self {
    self.code = Some(code.into());
    self
  }

  pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
    self.hints.push(hint.into());
    self
  }

  pub fn with_hints(
    mut self,
    hints: impl IntoIterator<Item = impl Into<String>>,
  ) -> Self {
    self.hints.extend(hints.into_iter().map(Into::into));
    self
  }

  pub fn with_exit_code(mut self, code: i32) -> Self {
    self.exit_code = code;
    self
  }
}

impl fmt::Display for CliError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(&self.message)
  }
}

impl std::error::Error for CliError {}

/// A single table cell whose width is measured from `plain` while `styled`
/// carries the rendered (possibly ANSI-colored) string.
#[derive(Clone, Debug)]
pub struct Cell {
  pub plain: String,
  pub styled: String,
}

impl Cell {
  pub fn plain(text: impl Into<String>) -> Self {
    let text = text.into();
    Cell {
      styled: text.clone(),
      plain: text,
    }
  }

  pub fn styled(plain: impl Into<String>, styled: impl Into<String>) -> Self {
    Cell {
      plain: plain.into(),
      styled: styled.into(),
    }
  }

  fn width(&self) -> usize {
    self.plain.width()
  }
}

/// Column-aligned plain/ANSI table without trailing whitespace.
#[derive(Default)]
pub struct Table {
  indent: usize,
  gap: usize,
  rows: Vec<Vec<Cell>>,
}

impl Table {
  pub fn new() -> Self {
    Table {
      indent: 0,
      gap: 2,
      rows: Vec::new(),
    }
  }

  pub fn indent(mut self, spaces: usize) -> Self {
    self.indent = spaces;
    self
  }

  pub fn row(&mut self, cells: Vec<Cell>) {
    self.rows.push(cells);
  }

  pub fn is_empty(&self) -> bool {
    self.rows.is_empty()
  }

  pub fn render(&self) -> String {
    if self.rows.is_empty() {
      return String::new();
    }
    let cols = self.rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut widths = vec![0usize; cols];
    for row in &self.rows {
      for (i, cell) in row.iter().enumerate() {
        widths[i] = widths[i].max(cell.width());
      }
    }
    let prefix = " ".repeat(self.indent);
    let sep = " ".repeat(self.gap);
    let mut out = String::new();
    for (r_idx, row) in self.rows.iter().enumerate() {
      if r_idx > 0 {
        out.push('\n');
      }
      out.push_str(&prefix);
      // Drop trailing empty cells so we never emit trailing whitespace.
      let last_non_empty = row
        .iter()
        .rposition(|c| !c.plain.is_empty())
        .map(|i| i + 1)
        .unwrap_or(0);
      for (i, cell) in row[..last_non_empty].iter().enumerate() {
        if i > 0 {
          out.push_str(&sep);
        }
        out.push_str(&cell.styled);
        if i + 1 < last_non_empty {
          let pad = widths[i].saturating_sub(cell.width());
          for _ in 0..pad {
            out.push(' ');
          }
        }
      }
    }
    out
  }
}

/// Aligned `Key:  Value` block.
#[derive(Default)]
pub struct KvList {
  indent: usize,
  rows: Vec<(String, String)>,
}

impl KvList {
  pub fn new() -> Self {
    KvList {
      indent: 0,
      rows: Vec::new(),
    }
  }

  pub fn indent(mut self, spaces: usize) -> Self {
    self.indent = spaces;
    self
  }

  pub fn push(&mut self, key: impl Into<String>, value: impl Into<String>) {
    self.rows.push((key.into(), value.into()));
  }

  pub fn render(&self, style: &StreamStyle) -> String {
    let key_w = self
      .rows
      .iter()
      .map(|(k, _)| k.width() + 1) // include ':'
      .max()
      .unwrap_or(0);
    let prefix = " ".repeat(self.indent);
    let mut out = String::new();
    for (i, (key, value)) in self.rows.iter().enumerate() {
      if i > 0 {
        out.push('\n');
      }
      let label = format!("{key}:");
      let pad = key_w.saturating_sub(label.width()) + 2;
      out.push_str(&prefix);
      out.push_str(&style.dim(&label));
      for _ in 0..pad {
        out.push(' ');
      }
      out.push_str(value);
    }
    out
  }
}

/// Optimal String Alignment (Damerau-Levenshtein) distance between two
/// strings (case-insensitive on ASCII).
pub fn edit_distance(a: &str, b: &str) -> usize {
  let a: Vec<char> = a.chars().map(|c| c.to_ascii_lowercase()).collect();
  let b: Vec<char> = b.chars().map(|c| c.to_ascii_lowercase()).collect();
  let m = a.len();
  let n = b.len();
  if m == 0 {
    return n;
  }
  if n == 0 {
    return m;
  }
  let mut dp = vec![vec![0usize; n + 1]; m + 1];
  for (i, row) in dp.iter_mut().enumerate() {
    row[0] = i;
  }
  for (j, cell) in dp[0].iter_mut().enumerate() {
    *cell = j;
  }
  for i in 1..=m {
    for j in 1..=n {
      let cost = usize::from(a[i - 1] != b[j - 1]);
      let mut best = (dp[i - 1][j] + 1)
        .min(dp[i][j - 1] + 1)
        .min(dp[i - 1][j - 1] + cost);
      if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
        best = best.min(dp[i - 2][j - 2] + 1);
      }
      dp[i][j] = best;
    }
  }
  dp[m][n]
}

/// Returns up to `limit` close matches for `needle` from `candidates`.
/// Matches by exact segment (e.g. `api` -> `services/api`), prefix, or small
/// Damerau-Levenshtein edit distance.
pub fn suggest_closest<'a>(
  needle: &str,
  candidates: impl IntoIterator<Item = &'a str>,
  limit: usize,
) -> Vec<&'a str> {
  if needle.is_empty() || limit == 0 {
    return Vec::new();
  }
  let needle_lower = needle.to_ascii_lowercase();
  let max_dist = match needle.chars().count() {
    0..=2 => 1,
    3..=5 => 2,
    _ => 3,
  };

  let mut scored: Vec<(usize, usize, &'a str)> = Vec::new();
  for candidate in candidates {
    if candidate == needle {
      continue;
    }
    let cand_lower = candidate.to_ascii_lowercase();
    // Tier 0: exact match on the last path segment (`web` -> `services/web`).
    if let Some((_, tail)) = cand_lower.rsplit_once('/')
      && tail == needle_lower
    {
      scored.push((0, candidate.len(), candidate));
      continue;
    }
    // Tier 1: edit distance on full candidate.
    let full_dist = edit_distance(&needle_lower, &cand_lower);
    if full_dist <= max_dist {
      scored.push((full_dist, candidate.len(), candidate));
      continue;
    }
    // Tier 2: close edit distance on last path segment.
    if let Some((_, tail)) = cand_lower.rsplit_once('/') {
      let tail_dist = edit_distance(&needle_lower, tail);
      if tail_dist <= max_dist.min(2) {
        scored.push((tail_dist + 1, candidate.len(), candidate));
        continue;
      }
    }
    // Tier 3: prefix match (for inputs of length >= 2).
    if needle_lower.len() >= 2 && cand_lower.starts_with(&needle_lower) {
      scored.push((max_dist + 1, candidate.len(), candidate));
    }
  }

  scored.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(b.2)));
  scored.dedup_by(|a, b| a.2 == b.2);
  if let Some(&(best, _, _)) = scored.first()
    && best <= 1
  {
    scored.retain(|&(score, _, _)| score == best);
  }
  scored.into_iter().take(limit).map(|(_, _, c)| c).collect()
}

/// Formats a list of suggestions into a `did you mean ...?` hint string.
pub fn did_you_mean_hint(suggestions: &[&str]) -> Option<String> {
  match suggestions {
    [] => None,
    [one] => Some(format!("did you mean `{one}`?")),
    many => {
      let quoted: Vec<String> = many.iter().map(|s| format!("`{s}`")).collect();
      Some(format!("did you mean one of {}?", quoted.join(", ")))
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn color_mode_respects_explicit_choices() {
    assert!(ColorMode::Always.enabled(false));
    assert!(!ColorMode::Never.enabled(true));
  }

  #[test]
  fn detect_from_args_finds_json_and_color_before_double_dash() {
    let args: Vec<String> = ["start", "--color=always", "--json", "--", "echo"]
      .into_iter()
      .map(String::from)
      .collect();
    let out = Output::detect_from_args(&args);
    assert!(out.json);
    assert_eq!(out.color_mode, ColorMode::Always);

    let after_dash: Vec<String> =
      ["run", "x", "--", "--json", "--color=always"]
        .into_iter()
        .map(String::from)
        .collect();
    let out = Output::detect_from_args(&after_dash);
    assert!(!out.json);
    assert_eq!(out.color_mode, ColorMode::Auto);
  }

  #[test]
  fn table_aligns_columns_with_ansi_and_unicode() {
    let mut table = Table::new();
    table.row(vec![
      Cell::plain("db"),
      Cell::styled("ready", "\x1b[32mready\x1b[0m"),
    ]);
    table.row(vec![
      Cell::plain("services/api"),
      Cell::styled("running", "\x1b[33mrunning\x1b[0m"),
      Cell::plain("42%"),
    ]);
    let rendered = table.render();
    assert_eq!(
      rendered,
      "db            \x1b[32mready\x1b[0m\nservices/api  \x1b[33mrunning\x1b[0m  42%"
    );
  }

  #[test]
  fn kv_list_aligns_keys_cleanly() {
    let mut kv = KvList::new();
    kv.push("Selected", "/usr/bin/dekit");
    kv.push("Active", "not running");
    let rendered = kv.render(&StreamStyle::plain());
    assert_eq!(
      rendered,
      "Selected:  /usr/bin/dekit\nActive:    not running"
    );
  }

  #[test]
  fn edit_distance_handles_transpositions() {
    assert_eq!(edit_distance("statr", "start"), 1);
    assert_eq!(edit_distance("stats", "start"), 2);
    assert_eq!(edit_distance("servies/web", "services/web"), 1);
  }

  #[test]
  fn suggest_closest_matches_typos_and_path_segments() {
    let cmds = ["start", "stop", "restart", "status", "logs", "ls"];
    assert_eq!(suggest_closest("statr", cmds, 3), vec!["start"]);

    let tasks = ["services/web", "services/api", "db", "worker"];
    assert_eq!(suggest_closest("web", tasks, 3), vec!["services/web"]);
    assert_eq!(
      suggest_closest("servies/api", tasks, 3),
      vec!["services/api"]
    );
    assert_eq!(suggest_closest("workr", tasks, 3), vec!["worker"]);
  }
}
