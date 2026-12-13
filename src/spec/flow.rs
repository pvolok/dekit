//! A value as one line of YAML, in flow style, to show it.

use std::fmt::Write as _;

use serde_yaml::Value;

/// `v` in flow style: `[sh, -c, "a b"]`.
pub fn flow(v: &Value) -> String {
  match v {
    Value::Null => "null".to_string(),
    Value::Bool(b) => b.to_string(),
    Value::Number(n) => n.to_string(),
    Value::String(s) if plain_ok(s) => s.clone(),
    Value::String(s) => double_quoted(s),
    Value::Sequence(items) => {
      let items: Vec<_> = items.iter().map(flow).collect();
      format!("[{}]", items.join(", "))
    }
    Value::Mapping(map) => {
      let items: Vec<_> = map
        .iter()
        .map(|(key, value)| format!("{}: {}", flow(key), flow(value)))
        .collect();
      format!("{{{}}}", items.join(", "))
    }
    Value::Tagged(tagged) => format!("{} {}", tagged.tag, flow(&tagged.value)),
  }
}

fn is_unprintable(c: char) -> bool {
  c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{feff}')
}

/// Whether `s` reads back as the same string written plain. One with
/// spaces is quoted too, so that `[sh, -c, "a b"]` shows its items.
fn plain_ok(s: &str) -> bool {
  !s.contains([',', '[', ']', '{', '}', ' '])
    && !s.ends_with(':')
    && !s.chars().any(is_unprintable)
    && !yaml11_special(s)
    && matches!(serde_yaml::from_str::<Value>(s), Ok(Value::String(t)) if t == s)
}

/// Strings that YAML 1.1 parsers read as booleans, nulls or numbers.
fn yaml11_special(s: &str) -> bool {
  const WORDS: &[&str] = &[
    "y", "yes", "n", "no", "on", "off", "true", "false", "null", "~",
  ];
  let lower = s.to_ascii_lowercase();
  if WORDS.contains(&lower.as_str()) {
    return true;
  }
  let t = lower.strip_prefix(['+', '-']).unwrap_or(&lower);
  matches!(t, ".inf" | ".nan")
    || (t.starts_with(|c: char| c.is_ascii_digit() || c == '.')
      && t.chars().any(|c| c.is_ascii_digit())
      && t
        .chars()
        .all(|c| c.is_ascii_hexdigit() || "xo_.:+-".contains(c)))
}

fn double_quoted(s: &str) -> String {
  let mut out = String::with_capacity(s.len() + 2);
  out.push('"');
  for c in s.chars() {
    match c {
      '"' => out.push_str("\\\""),
      '\\' => out.push_str("\\\\"),
      '\n' => out.push_str("\\n"),
      '\t' => out.push_str("\\t"),
      '\r' => out.push_str("\\r"),
      '\0' => out.push_str("\\0"),
      c if is_unprintable(c) => {
        let _ = write!(out, "\\u{:04X}", c as u32);
      }
      c => out.push(c),
    }
  }
  out.push('"');
  out
}
