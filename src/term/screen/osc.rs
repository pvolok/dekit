//! Operating system commands: title, colors, hyperlinks, clipboard,
//! notifications.

use std::sync::Arc;

use crate::term::{color::Rgb, style::Link, vt::emit};

use super::{NotifyUrgency, Progress, Screen, VtEvent};

/// Cap on accumulated bytes of a chunked `OSC 99` notification.
const MAX_NOTIFY_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug)]
pub(super) struct PendingNotify {
  id: Option<String>,
  title: String,
  body: String,
  urgency: NotifyUrgency,
}

impl Screen {
  pub(super) fn osc(&mut self, data: &[u8]) {
    let Ok(s) = std::str::from_utf8(data) else {
      return;
    };
    let (ps, pt) = match s.split_once(';') {
      Some((ps, pt)) => (ps, pt),
      None => (s, ""),
    };
    let Ok(code) = ps.parse::<u32>() else {
      return;
    };
    match code {
      0 | 2 => self.set_title(pt),
      // Icon name.
      1 => (),
      4 => self.osc_palette(pt),
      // 5 (special colors), 6/106 (color mode) are not ours.
      7 => self.set_cwd(pt),
      8 => self.osc_hyperlink(pt),
      9 => self.osc_9(pt),
      10 | 11 | 12 | 17 | 19 => self.osc_dynamic_color(code, pt),
      // Pointer shape: the client's business, nothing to keep.
      22 => (),
      52 => self.osc_clipboard(pt),
      99 => self.osc_notify_99(pt),
      104 => self.reset_palette(pt),
      110 => self.dynamic_fg = None,
      111 => self.dynamic_bg = None,
      112 => self.dynamic_cursor = None,
      // Shell integration marks (not forwarded: diffing paints do not track prompt rows).
      133 => (),
      777 => self.osc_notify_777(pt),
      1337 => self.osc_1337(pt),
      // iTerm2 inline images and other proprietary commands.
      _ => log::debug!("Ignored OSC {code}"),
    }
  }

  fn set_title(&mut self, title: &str) {
    if self.title.as_ref() != title {
      self.title = Arc::from(title);
    }
  }

  fn set_cwd(&mut self, cwd: &str) {
    if cwd.is_empty() {
      self.cwd = None;
    } else if self.cwd.as_deref() != Some(cwd) {
      self.cwd = Some(Arc::from(cwd));
    }
  }

  /// OSC 9: ConEmu / Windows Terminal subcommands (`9;4;...` progress,
  /// `9;9;...` cwd, `9;1..=12` control commands) or iTerm2 / ConEmu
  /// desktop notification (`9;<message>`).
  fn osc_9(&mut self, pt: &str) {
    let first = pt.split(';').next().unwrap_or("");
    match first {
      "4" => self.osc_progress(pt),
      // ConEmu / Windows Terminal subcommands (sleep, msgbox, title, wait,
      // macro, cwd, etc.): never desktop notifications.
      "1" | "2" | "3" | "5" | "6" | "7" | "8" | "9" | "10" | "11" | "12" => (),
      _ if !pt.is_empty() => {
        self.events.push(VtEvent::Notify {
          title: String::new(),
          body: pt.to_string(),
          urgency: NotifyUrgency::Normal,
        });
      }
      _ => (),
    }
  }

  /// OSC 9 ; 4 ; state [; progress]
  fn osc_progress(&mut self, pt: &str) {
    let mut parts = pt.split(';');
    let _sub = parts.next(); // "4"
    let state = parts.next().unwrap_or("0");
    let value = parts.next().filter(|s| !s.is_empty()).and_then(|s| match s
      .parse::<u32>()
    {
      Ok(v) => Some(v.min(100) as u8),
      Err(err) if *err.kind() == std::num::IntErrorKind::PosOverflow => {
        Some(100)
      }
      Err(_) => None,
    });
    let prev_value = match self.progress {
      Some(Progress::Normal(v)) => Some(v),
      Some(Progress::Error(v)) | Some(Progress::Paused(v)) => v,
      Some(Progress::Indeterminate) | None => None,
    };
    self.progress = match state {
      "0" => None,
      "1" => Some(Progress::Normal(value.unwrap_or(0))),
      "2" => Some(Progress::Error(value.or(prev_value))),
      "3" => Some(Progress::Indeterminate),
      "4" => Some(Progress::Paused(value.or(prev_value))),
      _ => return,
    };
  }

  /// OSC 99 ; metadata ; payload (kitty desktop notification protocol).
  fn osc_notify_99(&mut self, pt: &str) {
    let (meta, payload) = match pt.split_once(';') {
      Some(split) => split,
      None => (pt, ""),
    };
    let mut id: Option<&str> = None;
    let mut done = true;
    let mut part = "title";
    let mut base64_encoded = false;
    let mut urgency: Option<NotifyUrgency> = None;

    for kv in meta.split(':') {
      let Some((k, v)) = kv.split_once('=') else {
        continue;
      };
      match k {
        "i" => id = Some(v),
        "d" => done = v != "0",
        "p" => part = v,
        "e" => base64_encoded = v == "1",
        "u" => {
          urgency = match v {
            "0" => Some(NotifyUrgency::Low),
            "1" => Some(NotifyUrgency::Normal),
            "2" => Some(NotifyUrgency::Critical),
            _ => None,
          };
        }
        _ => (),
      }
    }

    if part == "?" {
      let mut reply = Vec::new();
      reply.extend_from_slice(b"\x1b]99;");
      if let Some(id) = id
        && !id.is_empty()
        && id.bytes().all(|b| {
          b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'+' | b'.')
        })
      {
        reply.extend_from_slice(b"i=");
        reply.extend_from_slice(id.as_bytes());
        reply.push(b':');
      }
      reply.extend_from_slice(b"p=?;p=title,body,?:e=0,1:u=0,1,2\x1b\\");
      self.events.push(VtEvent::Reply(reply));
      return;
    }

    if matches!(part, "close" | "alive") {
      return;
    }

    let decoded = if base64_encoded {
      use base64::Engine as _;
      let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(payload)
      else {
        return;
      };
      std::borrow::Cow::Owned(String::from_utf8_lossy(&bytes).into_owned())
    } else {
      std::borrow::Cow::Borrowed(payload)
    };

    let mut pending = match self.pending_notify.take() {
      Some(existing) if existing.id.as_deref() == id => existing,
      _ => PendingNotify {
        id: id.map(str::to_string),
        title: String::new(),
        body: String::new(),
        urgency: NotifyUrgency::Normal,
      },
    };
    if let Some(u) = urgency {
      pending.urgency = u;
    }
    let remaining =
      MAX_NOTIFY_BYTES.saturating_sub(pending.title.len() + pending.body.len());
    if remaining > 0 {
      let text = truncate_utf8(&decoded, remaining);
      match part {
        "title" => pending.title.push_str(text),
        "body" => pending.body.push_str(text),
        _ => (),
      }
    }

    if done {
      if !pending.title.is_empty() || !pending.body.is_empty() {
        self.events.push(VtEvent::Notify {
          title: pending.title,
          body: pending.body,
          urgency: pending.urgency,
        });
      }
    } else {
      self.pending_notify = Some(pending);
    }
  }

  /// OSC 1337 (iTerm2): RequestAttention.
  fn osc_1337(&mut self, pt: &str) {
    if let Some(val) = pt.strip_prefix("RequestAttention=")
      && !val.is_empty()
    {
      self.events.push(VtEvent::Attention(val.to_string()));
    }
  }

  /// OSC 8 ; params ; uri
  fn osc_hyperlink(&mut self, pt: &str) {
    let (params, uri) = match pt.split_once(';') {
      Some(split) => split,
      None => ("", pt),
    };
    if uri.is_empty() {
      self.set_link(None);
      return;
    }
    let id = params
      .split(':')
      .filter_map(|kv| kv.split_once('='))
      .find(|(k, _)| *k == "id")
      .map(|(_, v)| v.to_string());
    self.set_link(Some(Link {
      uri: uri.to_string(),
      id,
    }));
  }

  /// OSC 4 ; idx ; spec [; idx ; spec]...  with `?` as a query.
  fn osc_palette(&mut self, pt: &str) {
    let mut parts = pt.split(';');
    while let (Some(idx), Some(spec)) = (parts.next(), parts.next()) {
      let Ok(idx) = idx.parse::<u8>() else {
        continue;
      };
      if spec == "?" {
        let rgb = self.palette.idx(idx);
        let mut out = Vec::new();
        emit::osc_color_reply(&mut out, 4, Some(idx), rgb);
        self.events.push(VtEvent::Reply(out));
      } else if let Some(rgb) = parse_color_spec(spec)
        && idx < 16
      {
        self.palette.ansi[idx as usize] = rgb;
      }
    }
  }

  fn reset_palette(&mut self, pt: &str) {
    let default = crate::term::Palette::dark();
    if pt.is_empty() {
      self.palette.ansi = default.ansi;
      return;
    }
    for idx in pt.split(';').filter_map(|i| i.parse::<u8>().ok()) {
      if idx < 16 {
        self.palette.ansi[idx as usize] = default.ansi[idx as usize];
      }
    }
  }

  /// OSC 10/11/12: foreground, background, cursor color; `?` queries.
  fn osc_dynamic_color(&mut self, code: u32, pt: &str) {
    // One command may carry specs for consecutive codes: `OSC 10;fg;bg`.
    for (i, spec) in pt.split(';').enumerate() {
      let code = code + i as u32;
      let current = match code {
        10 => self.dynamic_fg.unwrap_or(self.palette.fg),
        11 => self.dynamic_bg.unwrap_or(self.palette.bg),
        12 => self.dynamic_cursor.unwrap_or(self.palette.fg),
        _ => self.palette.fg,
      };
      if spec == "?" {
        let mut out = Vec::new();
        emit::osc_color_reply(&mut out, code, None, current);
        self.events.push(VtEvent::Reply(out));
      } else if let Some(rgb) = parse_color_spec(spec) {
        match code {
          10 => self.dynamic_fg = Some(rgb),
          11 => self.dynamic_bg = Some(rgb),
          12 => self.dynamic_cursor = Some(rgb),
          _ => (),
        }
      }
    }
  }

  /// OSC 52 ; selection ; base64 — `?` asks for the clipboard, which a
  /// program may not read through dekit.
  fn osc_clipboard(&mut self, pt: &str) {
    let Some((_selection, data)) = pt.split_once(';') else {
      return;
    };
    if data == "?" {
      return;
    }
    use base64::Engine as _;
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data)
    else {
      return;
    };
    let text = String::from_utf8_lossy(&bytes).into_owned();
    self.events.push(VtEvent::SetClipboard(text));
  }

  /// OSC 777 ; notify ; title ; body
  fn osc_notify_777(&mut self, pt: &str) {
    let mut parts = pt.splitn(3, ';');
    if parts.next() != Some("notify") {
      return;
    }
    let title = parts.next().unwrap_or("").to_string();
    let body = parts.next().unwrap_or("").to_string();
    if !title.is_empty() || !body.is_empty() {
      self.events.push(VtEvent::Notify {
        title,
        body,
        urgency: NotifyUrgency::Normal,
      });
    }
  }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
  if s.len() <= max_bytes {
    return s;
  }
  let mut end = max_bytes;
  while end > 0 && !s.is_char_boundary(end) {
    end -= 1;
  }
  &s[..end]
}

/// `rgb:rr/gg/bb`, `rgb:rrrr/gggg/bbbb`, or `#rrggbb`.
pub fn parse_color_spec(spec: &str) -> Option<Rgb> {
  if let Some(hex) = spec.strip_prefix('#') {
    if hex.len() != 6 {
      return None;
    }
    let v = u32::from_str_radix(hex, 16).ok()?;
    return Some(Rgb((v >> 16) as u8, (v >> 8) as u8, v as u8));
  }
  let rest = spec.strip_prefix("rgb:")?;
  let mut parts = rest.split('/');
  let mut channel = || -> Option<u8> {
    let part = parts.next()?;
    if part.is_empty() || part.len() > 4 {
      return None;
    }
    let v = u32::from_str_radix(part, 16).ok()?;
    // Scale any width to 8 bits.
    let max = (1u32 << (4 * part.len() as u32)) - 1;
    Some((v * 255 / max.max(1)) as u8)
  };
  Some(Rgb(channel()?, channel()?, channel()?))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn color_specs() {
    assert_eq!(parse_color_spec("#ff0080"), Some(Rgb(255, 0, 128)));
    assert_eq!(parse_color_spec("rgb:ff/00/80"), Some(Rgb(255, 0, 128)));
    assert_eq!(parse_color_spec("rgb:ffff/0/8080"), Some(Rgb(255, 0, 128)));
    assert_eq!(parse_color_spec("rgb:f/0/8"), Some(Rgb(255, 0, 136)));
    // One to four digits a channel, as xterm takes.
    assert_eq!(parse_color_spec("rgb:ffffffff/0/0"), None);
    assert_eq!(parse_color_spec("rgb:fffffff/0/0"), None);
    assert_eq!(parse_color_spec("rgb:/0/0"), None);
    assert_eq!(parse_color_spec("#ff00"), None);
  }
}
