//! Images a screen holds, as the program transmitted them.

use std::{
  collections::HashMap,
  sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
  },
};

use bytes::Bytes;

/// Identifies an image for as long as it exists, across every screen it
/// is copied into: a painter caches what it sent by this.
pub type ImageKey = u64;

fn next_key() -> ImageKey {
  static NEXT: AtomicU64 = AtomicU64::new(1);
  NEXT.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Format {
  /// 24-bit RGB.
  Rgb,
  /// 32-bit RGBA.
  Rgba,
  Png,
}

impl Format {
  pub fn from_code(code: u32) -> Option<Format> {
    match code {
      24 => Some(Format::Rgb),
      32 => Some(Format::Rgba),
      100 => Some(Format::Png),
      _ => None,
    }
  }

  pub fn code(self) -> u32 {
    match self {
      Format::Rgb => 24,
      Format::Rgba => 32,
      Format::Png => 100,
    }
  }

  pub fn bytes_per_pixel(self) -> Option<usize> {
    match self {
      Format::Rgb => Some(3),
      Format::Rgba => Some(4),
      Format::Png => None,
    }
  }
}

/// Pixel data as transmitted: still compressed when it was.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImageData {
  pub format: Format,
  pub zlib: bool,
  pub width: u32,
  pub height: u32,
  pub bytes: Bytes,
}

/// An animation frame (`a=f`), kept to be replayed to a terminal.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AnimationFrame {
  pub data: ImageData,
  /// The frame's control keys other than the data's, as sent.
  pub control: String,
}

/// Animation operations in arrival order: edits and compositions cannot
/// be replayed independently without changing their result.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AnimationCommand {
  Frame(AnimationFrame),
  Control(String),
}

impl AnimationCommand {
  fn bytes(&self) -> usize {
    std::mem::size_of::<Self>()
      + match self {
        Self::Frame(frame) => frame.data.bytes.len() + frame.control.len(),
        Self::Control(control) => control.len(),
      }
  }
}

/// An image with its frames and the animation commands applied to it.
#[derive(Clone, Debug)]
pub struct Image {
  pub key: ImageKey,
  /// The program's id (`i`), 0 when it used a number only.
  pub id: u32,
  /// The program's number (`I`), 0 when none.
  pub number: u32,
  pub data: ImageData,
  pub commands: Vec<AnimationCommand>,
  /// Total number of animation frames (1 for the root frame alone).
  pub frames: u32,
  /// Sent with neither id nor number (or drawn as sixel): no program
  /// can name it again, so its data goes once nothing shows it. Its id
  /// is one `ImageStore::allocate_id` gave out.
  pub anonymous: bool,
}

/// Where `ImageStore::allocate_id` hands out ids: kitty's own range.
const ALLOCATED_IDS: u32 = 0x8000_0000;

impl Image {
  pub fn bytes(&self) -> usize {
    self.data.bytes.len()
      + self
        .commands
        .iter()
        .map(AnimationCommand::bytes)
        .sum::<usize>()
  }
}

/// Images by key, as frames carry them.
pub type ImageTable = HashMap<ImageKey, Arc<Image>>;

/// Kitty keeps 320 MiB of image data; so do we.
pub const MAX_STORE_BYTES: usize = 320 * 1024 * 1024;
/// One image larger than this is refused.
pub const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, Default)]
pub struct ImageStore {
  by_id: HashMap<u32, ImageKey>,
  /// Images per number (`I`), oldest to newest; lookups take the newest.
  by_number: HashMap<u32, Vec<ImageKey>>,
  images: Arc<ImageTable>,
  bytes: usize,
  /// The next id to give an image transmitted by number.
  next_id: u32,
  /// Keys evicted by `enforce_quota` since the last `take_evicted`.
  evicted: Vec<ImageKey>,
}

/// Result of deleting a single animation frame (`d=f` / `d=F`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameDeleteOutcome {
  /// Unknown image/frame, or `d=f` on a single-frame image (preserved).
  Noop,
  /// Deleted one frame from a multi-frame image.
  DeletedFrame,
  /// `d=F` deleted the sole frame: the image has been removed and its
  /// placements should be removed too.
  RemoveImage(ImageKey),
}

impl ImageStore {
  pub fn table(&self) -> Arc<ImageTable> {
    self.images.clone()
  }

  pub fn get(&self, id: u32) -> Option<Arc<Image>> {
    self
      .by_id
      .get(&id)
      .and_then(|key| self.images.get(key))
      .cloned()
  }

  pub fn get_ref(&self, id: u32) -> Option<&Image> {
    self
      .by_id
      .get(&id)
      .and_then(|key| self.images.get(key))
      .map(Arc::as_ref)
  }

  /// The key of the image with id `id`.
  pub fn key_of(&self, id: u32) -> Option<ImageKey> {
    self.by_id.get(&id).copied()
  }

  /// Keys of all stored images whose id is in `lo..=hi`.
  pub fn keys_in_id_range(&self, lo: u32, hi: u32) -> Vec<ImageKey> {
    if lo > hi {
      return Vec::new();
    }
    self
      .by_id
      .iter()
      .filter(|&(&id, _)| id >= lo && id <= hi)
      .map(|(_, &key)| key)
      .collect()
  }

  pub fn get_by_number(&self, number: u32) -> Option<Arc<Image>> {
    self
      .by_number
      .get(&number)
      .and_then(|keys| keys.last())
      .and_then(|key| self.images.get(key))
      .cloned()
  }

  pub fn get_by_number_ref(&self, number: u32) -> Option<&Image> {
    self
      .by_number
      .get(&number)
      .and_then(|keys| keys.last())
      .and_then(|key| self.images.get(key))
      .map(Arc::as_ref)
  }

  /// Keys evicted by quota enforcement since the last call, for screens
  /// to remove their placements (and relative children).
  pub fn take_evicted(&mut self) -> Vec<ImageKey> {
    std::mem::take(&mut self.evicted)
  }

  pub fn get_by_key(&self, key: ImageKey) -> Option<Arc<Image>> {
    self.images.get(&key).cloned()
  }

  pub fn len(&self) -> usize {
    self.images.len()
  }

  pub fn is_empty(&self) -> bool {
    self.images.is_empty()
  }

  pub fn bytes(&self) -> usize {
    self.bytes
  }

  pub fn keys(&self) -> impl Iterator<Item = ImageKey> + '_ {
    self.images.keys().copied()
  }

  /// An unused id, above 2^31 as in kitty, for an image the program
  /// sent by number or without any id.
  pub fn allocate_id(&mut self) -> u32 {
    loop {
      let id = ALLOCATED_IDS.wrapping_add(self.next_id);
      self.next_id = self.next_id.wrapping_add(1);
      if !self.by_id.contains_key(&id) && id != 0 {
        return id;
      }
    }
  }

  /// Stores an image under `id` (and `number`, when not 0), replacing
  /// one with the same id. An anonymous image that holds `id` is not the
  /// program's: it moves to another id instead. Returns the image.
  pub fn insert(
    &mut self,
    id: u32,
    number: u32,
    data: ImageData,
  ) -> Arc<Image> {
    self.free_id_of_anonymous(id);
    if let Some(old) = self.by_id.remove(&id) {
      self.remove_key(old);
    }
    self.insert_new(id, number, data, false)
  }

  /// Stores an image no program can name, under an id of its own.
  pub fn insert_anonymous(&mut self, data: ImageData) -> Arc<Image> {
    let id = self.allocate_id();
    self.insert_new(id, 0, data, true)
  }

  /// Moves an anonymous image off `id`, which a program now uses.
  fn free_id_of_anonymous(&mut self, id: u32) {
    let Some(key) = self.by_id.get(&id).copied() else {
      return;
    };
    if !self.images.get(&key).is_some_and(|image| image.anonymous) {
      return;
    }
    let new_id = self.allocate_id();
    self.by_id.remove(&id);
    self.by_id.insert(new_id, key);
    let table = Arc::make_mut(&mut self.images);
    let image = table.get_mut(&key).expect("image checked above");
    Arc::make_mut(image).id = new_id;
  }

  fn insert_new(
    &mut self,
    id: u32,
    number: u32,
    data: ImageData,
    anonymous: bool,
  ) -> Arc<Image> {
    let image = Arc::new(Image {
      key: next_key(),
      id,
      number,
      data,
      commands: Vec::new(),
      frames: 1,
      anonymous,
    });
    self.bytes += image.bytes();
    self.by_id.insert(id, image.key);
    if number != 0 {
      self.by_number.entry(number).or_default().push(image.key);
    }
    Arc::make_mut(&mut self.images).insert(image.key, image.clone());
    self.enforce_quota(image.key);
    image
  }

  /// Adds an animation frame: creates a new frame when `target_frame` is
  /// 0 or greater than the current frame count, or edits the existing
  /// 1-based frame when `1 <= target_frame <= frames`. Returns the
  /// affected 1-based frame number.
  /// Adds an animation frame (`a=f`). When `target_frame == 0` or
  /// `target_frame > frames`, creates a new frame and increments
  /// `frames`; otherwise edits `target_frame` in place. Returns the
  /// 1-based frame number that was created or edited.
  pub fn append_frame(
    &mut self,
    id: u32,
    frame: AnimationFrame,
    target_frame: u32,
  ) -> Result<u32, &'static str> {
    let key = self.push_command(id, AnimationCommand::Frame(frame))?;
    let table = Arc::make_mut(&mut self.images);
    let img = Arc::make_mut(table.get_mut(&key).expect("image checked above"));
    let frame_num = if target_frame == 0 || target_frame > img.frames {
      img.frames = img.frames.saturating_add(1);
      img.frames
    } else {
      target_frame
    };
    self.enforce_quota(key);
    Ok(frame_num)
  }

  /// Adds an animation operation. Refuse growth beyond the quota before
  /// changing the image, including histories made only of controls.
  /// Frame additions keep `Image::frames` consistent with `append_frame`.
  pub fn append(
    &mut self,
    id: u32,
    command: AnimationCommand,
  ) -> Result<(), &'static str> {
    match command {
      AnimationCommand::Frame(frame) => {
        let target = last_frame_number(&frame.control);
        self.append_frame(id, frame, target).map(|_| ())
      }
      AnimationCommand::Control(_) => {
        let key = self.push_command(id, command)?;
        self.enforce_quota(key);
        Ok(())
      }
    }
  }

  fn push_command(
    &mut self,
    id: u32,
    command: AnimationCommand,
  ) -> Result<ImageKey, &'static str> {
    let Some(key) = self.by_id.get(&id).copied() else {
      return Err("ENOENT:no such image");
    };
    let image = self.images.get(&key).ok_or("ENOENT:no such image")?;
    let added = command.bytes();
    if added > MAX_STORE_BYTES.saturating_sub(image.bytes()) {
      return Err("ENOSPC:animation exceeds image store quota");
    }
    let table = Arc::make_mut(&mut self.images);
    let image = table.get_mut(&key).expect("image checked above");
    Arc::make_mut(image).commands.push(command);
    self.bytes += added;
    Ok(key)
  }

  /// Deletes a single animation frame (`d=f` / `d=F`). Per Kitty's rules,
  /// out-of-range frame numbers clamp to the last frame (and `0` defaults to
  /// `1`). On a multi-frame image, records the control command in arrival
  /// order and decrements `frames`; on a sole frame, `d=f` preserves it
  /// while `d=F` removes the image from the store.
  pub fn delete_frame(
    &mut self,
    id: u32,
    free: bool,
    control: String,
  ) -> Result<FrameDeleteOutcome, &'static str> {
    let Some(key) = self.by_id.get(&id).copied() else {
      return Ok(FrameDeleteOutcome::Noop);
    };
    let Some(image) = self.images.get(&key) else {
      return Ok(FrameDeleteOutcome::Noop);
    };
    if image.frames <= 1 {
      if free {
        self.remove(id);
        return Ok(FrameDeleteOutcome::RemoveImage(key));
      }
      return Ok(FrameDeleteOutcome::Noop);
    }
    let command = AnimationCommand::Control(control);
    let added = command.bytes();
    if added > MAX_STORE_BYTES.saturating_sub(image.bytes()) {
      return Err("ENOSPC:animation exceeds image store quota");
    }
    let table = Arc::make_mut(&mut self.images);
    let image = table.get_mut(&key).expect("image checked above");
    let img = Arc::make_mut(image);
    img.commands.push(command);
    img.frames -= 1;
    self.bytes += added;
    self.enforce_quota(key);
    Ok(FrameDeleteOutcome::DeletedFrame)
  }

  pub fn remove(&mut self, id: u32) -> Option<ImageKey> {
    let key = self.by_id.remove(&id)?;
    self.remove_key(key);
    Some(key)
  }

  pub fn remove_key(&mut self, key: ImageKey) {
    if let Some(image) = Arc::make_mut(&mut self.images).remove(&key) {
      self.bytes = self.bytes.saturating_sub(image.bytes());
      self.by_id.retain(|_, k| *k != key);
      self.by_number.retain(|_, keys| {
        keys.retain(|k| *k != key);
        !keys.is_empty()
      });
    }
  }

  pub fn clear(&mut self) {
    *self = ImageStore::default();
  }

  /// Drops the oldest images while over the quota, never `keep`. Keys
  /// are given out in order, so the smallest is the oldest.
  fn enforce_quota(&mut self, keep: ImageKey) {
    while self.bytes > MAX_STORE_BYTES && self.images.len() > 1 {
      let Some(oldest) = self.images.keys().filter(|k| **k != keep).min()
      else {
        break;
      };
      let oldest = *oldest;
      self.remove_key(oldest);
      self.evicted.push(oldest);
    }
  }

  /// Restores an image from a snapshot under its own ids.
  pub fn insert_restored(&mut self, image: Image) {
    self.bytes += image.bytes();
    self.by_id.insert(image.id, image.key);
    if image.number != 0 {
      self
        .by_number
        .entry(image.number)
        .or_default()
        .push(image.key);
    }
    Arc::make_mut(&mut self.images).insert(image.key, Arc::new(image));
  }
}

/// A fresh identity for an image restored or composed.
pub fn fresh_key() -> ImageKey {
  next_key()
}

/// Parses the last `r=<n>` key in a replay control string, matching the
/// live parser's last-value-wins precedence.
pub(crate) fn last_frame_number(control: &str) -> u32 {
  control
    .split(',')
    .filter_map(|pair| pair.strip_prefix("r="))
    .filter_map(|val| val.parse::<u32>().ok())
    .next_back()
    .unwrap_or(0)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn data() -> ImageData {
    ImageData {
      format: Format::Rgba,
      zlib: false,
      width: 512,
      height: 512,
      bytes: vec![0; 1024 * 1024].into(),
    }
  }

  #[test]
  fn animation_quota_rejects_growth_without_changing_the_image() {
    let data = data();
    let mut store = ImageStore::default();
    store.insert(1, 0, data.clone());
    let frame = AnimationCommand::Frame(AnimationFrame {
      data: data.clone(),
      control: String::new(),
    });
    // Share the pixel allocation while accounting for every transmission.
    while store.bytes() + frame.bytes() <= MAX_STORE_BYTES {
      store.append(1, frame.clone()).unwrap();
    }
    let remaining = MAX_STORE_BYTES - store.bytes();
    let mut last = data;
    last.bytes = last
      .bytes
      .slice(..remaining - std::mem::size_of::<AnimationCommand>());
    store
      .append(
        1,
        AnimationCommand::Frame(AnimationFrame {
          data: last,
          control: String::new(),
        }),
      )
      .unwrap();
    assert_eq!(store.bytes(), MAX_STORE_BYTES);
    let published = store.get(1).unwrap();
    for command in [frame, AnimationCommand::Control("a=a,s=3".into())] {
      assert_eq!(
        store.append(1, command),
        Err("ENOSPC:animation exceeds image store quota")
      );
      assert_eq!(store.bytes(), MAX_STORE_BYTES);
      assert!(Arc::ptr_eq(&published, &store.get(1).unwrap()));
    }
    assert_eq!(
      store.append(2, AnimationCommand::Control("a=a,s=3".into())),
      Err("ENOENT:no such image")
    );
  }

  #[test]
  fn animation_growth_still_evicts_older_images() {
    let data = data();
    let mut store = ImageStore::default();
    store.insert(1, 0, data.clone());
    store.insert(2, 0, data.clone());
    let frame = AnimationCommand::Frame(AnimationFrame {
      data,
      control: String::new(),
    });
    while store.get(1).is_some() {
      store.append(2, frame.clone()).unwrap();
    }
    assert_eq!(store.len(), 1);
    assert!(store.bytes() <= MAX_STORE_BYTES);
    assert_eq!(store.bytes(), store.get(2).unwrap().bytes());
    assert_eq!(store.take_evicted().len(), 1);
    assert!(store.take_evicted().is_empty());
  }
}
