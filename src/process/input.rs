use std::collections::VecDeque;

/// What a program was sent and has not taken yet. Nobody waits for it to:
/// one that reads nothing can still be stopped, or frozen.
#[derive(Default)]
pub struct Input {
  bytes: VecDeque<u8>,
  /// How many of them, at most, are replies.
  replies: usize,
}

impl Input {
  /// What dekit answers a program for its user. One that asks and never
  /// reads is not owed more than so much.
  const MAX_REPLIES: usize = 64 * 1024;

  /// What the user typed or pasted: all of it gets there.
  pub fn typed(&mut self, bytes: &[u8]) {
    self.bytes.extend(bytes);
  }

  pub fn reply(&mut self, bytes: &[u8]) {
    if self.replies < Self::MAX_REPLIES {
      self.replies += bytes.len();
      self.bytes.extend(bytes);
    }
  }

  /// What goes next; empty once it has taken all.
  pub fn next(&self) -> &[u8] {
    self.bytes.as_slices().0
  }

  pub fn taken(&mut self, n: usize) {
    self.bytes.drain(..n);
    self.replies = self.replies.min(self.bytes.len());
  }

  /// All that is left.
  #[cfg_attr(windows, allow(dead_code))]
  pub fn to_vec(&self) -> Vec<u8> {
    self.bytes.iter().copied().collect()
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// A paste that waits costs the program no reply; replies nobody reads
  /// pile up only so far.
  #[test]
  fn replies_are_bounded_and_what_is_typed_is_not() {
    let mut input = Input::default();
    let paste = vec![b'x'; Input::MAX_REPLIES * 2];
    input.typed(&paste);
    input.reply(b"reply");
    assert_eq!(input.bytes.len(), paste.len() + 5);
    while input.bytes.len() < paste.len() + Input::MAX_REPLIES {
      input.reply(b"reply");
    }
    let full = input.bytes.len();
    input.reply(b"reply");
    assert_eq!(input.bytes.len(), full);
    input.typed(b"y");
    assert_eq!(input.bytes.len(), full + 1);
    // Once it reads again it is answered again.
    while !input.next().is_empty() {
      input.taken(input.next().len());
    }
    input.reply(b"reply");
    assert_eq!(input.next(), b"reply");
  }
}
