//! The kitty graphics protocol as it acts on a screen: transmissions
//! into the image store, placements on the grid, deletions, replies.

use std::sync::Arc;

use bytes::Bytes;

use super::{Screen, VtEvent};
use crate::term::{
  grid::Pos,
  image::{
    kitty::{
      Command, Pending, decode_payload, is_delete_command, parse_continuation,
      read_medium,
    },
    placement::{
      Placement, RelativeParent, SrcRect, cell_size, fresh_placement_key,
    },
    png,
    store::{
      AnimationCommand, AnimationFrame, Format, FrameDeleteOutcome, Image,
      ImageData, MAX_IMAGE_BYTES,
    },
  },
  vt::emit,
};

impl Screen {
  /// `ESC _ G body ESC \`: `body` is everything after the `G`.
  pub(crate) fn graphics_command(&mut self, body: &[u8]) {
    // Free any images dropped by earlier scrolls, erases, or cascades in
    // this output chunk before resolving image references.
    self.free_dropped_images();
    let (control, payload) = match body.iter().position(|b| *b == b';') {
      Some(i) => (&body[..i], &body[i + 1..]),
      None => (body, &b""[..]),
    };
    // Any delete command aborts an incomplete (or discarded) chunked transfer.
    if self.pending_image.is_some() && is_delete_command(control) {
      self.pending_image = None;
    }
    // A continuation chunk carries `m` (and optionally `q` or `a=f`).
    if let Some(pending) = &mut self.pending_image {
      let cont = parse_continuation(control);
      if pending.discarded {
        if !cont.more {
          self.pending_image = None;
        }
        return;
      }
      if let Some(q) = cont.quiet {
        pending.command.quiet = q;
      }
      let error = cont
        .error
        .or_else(|| {
          (!decode_payload(payload, &mut pending.data))
            .then_some("EINVAL:invalid base64 payload")
        })
        .or_else(|| {
          (pending.data.len() > MAX_IMAGE_BYTES)
            .then_some("EFBIG:image too large")
        });
      if let Some(error) = error {
        let cmd = pending.command.clone();
        if cont.more {
          pending.discarded = true;
          pending.data = Vec::new();
        } else {
          self.pending_image = None;
        }
        self.graphics_reply(&cmd, error);
        return;
      }
      if cont.more {
        return;
      }
      let pending = self.pending_image.take().expect("pending");
      self.finish_transmission(pending.command, pending.data);
      return;
    }
    let command = match Command::parse(control) {
      Ok(command) => command,
      Err(error) => {
        self.reject_initial(*error.command, error.message);
        return;
      }
    };
    if command.id != 0 && command.number != 0 {
      self.reject_initial(
        command,
        "EINVAL:cannot specify both image id and image number",
      );
      return;
    }
    match command.action {
      b't' | b'T' | b'q' | b'f' => {
        let mut data = Vec::new();
        if !decode_payload(payload, &mut data) {
          self.reject_initial(command, "EINVAL:invalid base64 payload");
          return;
        }
        if data.len() > MAX_IMAGE_BYTES {
          self.reject_initial(command, "EFBIG:image too large");
          return;
        }
        if command.more && command.medium == b'd' {
          self.pending_image = Some(Pending {
            command,
            data,
            discarded: false,
          });
          return;
        }
        self.finish_transmission(command, data);
      }
      b'p' => self.graphics_put(command),
      b'd' => self.graphics_delete(command),
      b'a' | b'c' => self.graphics_control(command),
      _ => self.graphics_reply(&command, "EINVAL:unknown action"),
    }
  }

  /// Replies with `error` for a rejected initial command, and when it
  /// opened a direct chunked transmission (`m=1`), keeps a discarded
  /// placeholder so continuation chunks are drained silently until `m=0`.
  fn reject_initial(&mut self, command: Command, error: &str) {
    self.graphics_reply(&command, error);
    if command.more
      && command.medium == b'd'
      && matches!(command.action, b't' | b'T' | b'q' | b'f')
    {
      self.pending_image = Some(Pending {
        command,
        data: Vec::new(),
        discarded: true,
      });
    }
  }

  fn graphics_reply(&mut self, command: &Command, status: &str) {
    self.graphics_reply_with_frame(command, 0, status);
  }

  fn graphics_reply_with_frame(
    &mut self,
    command: &Command,
    frame: u32,
    status: &str,
  ) {
    if command.quiet >= 2 || (command.quiet == 1 && status == "OK") {
      return;
    }
    // Kitty sends no OK acknowledgement when neither image id nor image
    // number was given, except for queries (`a=q`).
    if command.action != b'q'
      && command.id == 0
      && command.number == 0
      && status == "OK"
    {
      return;
    }
    let mut keys = Vec::new();
    if command.id != 0 {
      keys.push(format!("i={}", command.id));
    }
    if command.number != 0 {
      keys.push(format!("I={}", command.number));
    }
    if command.placement != 0 && frame == 0 {
      keys.push(format!("p={}", command.placement));
    }
    if frame != 0 && status == "OK" {
      keys.push(format!("r={frame}"));
    }
    let mut reply = Vec::new();
    emit::kitty_graphics(&mut reply, &keys.join(","), status.as_bytes());
    self.events.push(VtEvent::Reply(reply));
  }

  fn resolve_image(&self, command: &Command) -> Option<Arc<Image>> {
    if command.id != 0 {
      self.images.get(command.id)
    } else if command.number != 0 {
      self.images.get_by_number(command.number)
    } else {
      None
    }
  }

  /// Scalar metadata `(id, frames, width, height)` of the target image,
  /// without cloning its `Arc` (so `Arc::make_mut` avoids copying the
  /// command history on every animation update).
  fn resolve_image_meta(
    &self,
    command: &Command,
  ) -> Option<(u32, u32, u32, u32)> {
    let img = if command.id != 0 {
      self.images.get_ref(command.id)
    } else if command.number != 0 {
      self.images.get_by_number_ref(command.number)
    } else {
      None
    }?;
    Some((img.id, img.frames, img.data.width, img.data.height))
  }

  /// Frees the images in `keys` that no placement on either screen shows
  /// any more: all of them when `all`, else only anonymous ones, which
  /// kitty frees on any delete since nothing can place them again.
  fn free_unplaced_images(
    &mut self,
    mut keys: Vec<crate::term::image::ImageKey>,
    all: bool,
  ) {
    if keys.is_empty() {
      return;
    }
    keys.sort_unstable();
    keys.dedup();
    let placed: std::collections::HashSet<_> = self
      .grid
      .placements()
      .iter()
      .chain(self.alt_grid.placements().iter())
      .map(|p| p.key)
      .collect();
    for key in keys {
      if !placed.contains(&key)
        && let Some(image) = self.images.get_by_key(key)
        && (all || image.anonymous)
      {
        self.images.remove_key(key);
      }
    }
  }

  /// Takes the images the grids dropped (cell-bound placements written
  /// over, relative children gone with their parent).
  fn take_dropped_images(&mut self) -> Vec<crate::term::image::ImageKey> {
    let mut dropped = self.grid.take_dropped_images();
    dropped.append(&mut self.alt_grid.take_dropped_images());
    dropped
  }

  /// Frees the dropped images that are anonymous and shown nowhere; an
  /// image the program can name keeps its data until a delete frees it.
  pub(super) fn free_dropped_images(&mut self) {
    let dropped = self.take_dropped_images();
    self.free_unplaced_images(dropped, false);
  }

  /// Removes placements (and relative children) of images evicted by
  /// `ImageStore::enforce_quota`, freeing any orphaned child images.
  pub(crate) fn prune_evicted_images(&mut self) {
    let evicted = self.images.take_evicted();
    if !evicted.is_empty() {
      self.grid.remove_placements(|p| evicted.contains(&p.key));
      self
        .alt_grid
        .remove_placements(|p| evicted.contains(&p.key));
      self.free_dropped_images();
    }
  }

  /// A whole transmission (direct data joined, or a file read): checks
  /// it, stores it, and shows it when asked.
  fn finish_transmission(&mut self, mut command: Command, data: Vec<u8>) {
    let mut data = match command.medium {
      b'd' => data,
      b'f' | b't' | b's' => match read_medium(&command, &data) {
        Ok(data) => data,
        Err(error) => {
          self.graphics_reply(&command, error);
          return;
        }
      },
      _ => {
        self.graphics_reply(&command, "EINVAL:unknown transmission medium");
        return;
      }
    };
    let Some(format) = Format::from_code(command.format) else {
      self.graphics_reply(&command, "EINVAL:unknown format");
      return;
    };
    if data.len() > MAX_IMAGE_BYTES {
      self.graphics_reply(&command, "EFBIG:image too large");
      return;
    }

    // Animation frames (`a=f`): may address the target by `i` or `I`,
    // and may explicitly number a new frame (`r > frames`).
    if command.action == b'f' {
      let Some((target_id, target_frames, target_width, target_height)) =
        self.resolve_image_meta(&command)
      else {
        self.graphics_reply(&command, "ENOENT:no such image");
        return;
      };
      command.id = target_id;
      let is_new_frame = command.rows == 0 || command.rows > target_frames;
      if is_new_frame && command.cols > target_frames {
        self.graphics_reply(&command, "ENOENT:no such frame");
        return;
      }
      if data.is_empty() && command.width == 0 && command.height == 0 {
        // Translate a gap-only edit of an existing frame into `a=a` so
        // attached Kitty terminals actually apply it; reject other empty
        // `a=f` uploads rather than falsely acknowledging them.
        if command.rows > 0 && command.has_z && command.cols == 0 {
          if command.rows > target_frames {
            self.graphics_reply(&command, "ENOENT:no such frame");
            return;
          }
          let control = format!("a=a,r={},z={}", command.rows, command.z);
          let result = self
            .images
            .append(target_id, AnimationCommand::Control(control));
          self.prune_evicted_images();
          match result {
            Ok(()) => {
              self.graphics_reply_with_frame(&command, command.rows, "OK");
            }
            Err(error) => self.graphics_reply(&command, error),
          }
          return;
        }
        self.graphics_reply(&command, "EINVAL:missing image size");
        return;
      }
      let (width, height, stored_zlib) =
        match validate_image_data(format, &command, &mut data) {
          Ok(size) => size,
          Err(error) => {
            self.graphics_reply(&command, error);
            return;
          }
        };
      if u64::from(command.x)
        .checked_add(u64::from(width))
        .is_none_or(|end| end > u64::from(target_width))
        || u64::from(command.y)
          .checked_add(u64::from(height))
          .is_none_or(|end| end > u64::from(target_height))
      {
        self.graphics_reply(&command, "EINVAL:frame exceeds image dimensions");
        return;
      }
      let frame = AnimationFrame {
        data: ImageData {
          format,
          zlib: stored_zlib,
          width,
          height,
          bytes: Bytes::from(data),
        },
        control: command.extra.clone(),
      };
      let result = self.images.append_frame(target_id, frame, command.rows);
      self.prune_evicted_images();
      match result {
        Ok(frame_num) => {
          self.graphics_reply_with_frame(&command, frame_num, "OK");
        }
        Err(error) => self.graphics_reply(&command, error),
      }
      return;
    }

    let (width, height, stored_zlib) =
      match validate_image_data(format, &command, &mut data) {
        Ok(size) => size,
        Err(error) => {
          self.graphics_reply(&command, error);
          return;
        }
      };
    let image_data = ImageData {
      format,
      zlib: stored_zlib,
      width,
      height,
      bytes: Bytes::from(data),
    };

    if command.action == b'q' {
      self.graphics_reply(&command, "OK");
      return;
    }

    if command.id == 0 && command.number != 0 {
      command.id = self.images.allocate_id();
    }
    if command.id == 0 {
      // An image with no id or number: anonymous, placement id ignored,
      // and no OK acknowledgement sent. Unless it is shown, nothing can
      // name it again, so it is not kept.
      if command.action != b'T' {
        return;
      }
      let image = self.images.insert_anonymous(image_data);
      self.prune_evicted_images();
      command.placement = 0;
      if let Err(error) = self.place_image(&image, &command, false) {
        self.images.remove_key(image.key);
        self.graphics_reply(&command, error);
      }
      return;
    }
    // Replacing an existing image id removes any placements of the old
    // image (and their relative children), freeing any child images left
    // without placements. An anonymous image only moves to another id.
    if let Some(old) = self.images.get_ref(command.id)
      && !old.anonymous
    {
      let old_key = old.key;
      self.grid.remove_placements(|p| p.key == old_key);
      self.alt_grid.remove_placements(|p| p.key == old_key);
      self.free_dropped_images();
    }
    let image = self.images.insert(command.id, command.number, image_data);
    self.prune_evicted_images();
    if command.action == b'T' {
      match self.place_image(&image, &command, false) {
        Ok(()) => self.graphics_reply(&command, "OK"),
        Err(error) => self.graphics_reply(&command, error),
      }
      return;
    }
    self.graphics_reply(&command, "OK");
  }

  fn graphics_put(&mut self, command: Command) {
    let Some(image) = self.resolve_image(&command) else {
      self.graphics_reply(&command, "ENOENT:no such image");
      return;
    };
    let mut command = command;
    command.id = image.id;
    match self.place_image(&image, &command, false) {
      Ok(()) => self.graphics_reply(&command, "OK"),
      Err(error) => self.graphics_reply(&command, error),
    }
  }

  /// Puts an image at the cursor, as a virtual placement, or relative to
  /// a parent placement (`P`/`Q`/`H`/`V`), scrolling to make room as
  /// kitty does.
  pub(crate) fn place_image(
    &mut self,
    image: &Arc<Image>,
    command: &Command,
    cells: bool,
  ) -> Result<(), &'static str> {
    let src = SrcRect {
      x: command.x,
      y: command.y,
      w: command.w,
      h: command.h,
    }
    .resolve(image.data.width, image.data.height);
    let max_off_x = u32::from(self.cell_pixels.0.max(1) - 1);
    let max_off_y = u32::from(self.cell_pixels.1.max(1) - 1);
    let offset_x = command.off_x.min(max_off_x) as u16;
    let offset_y = command.off_y.min(max_off_y) as u16;
    let (cols, rows) = cell_size(
      src,
      command.cols,
      command.rows,
      u32::from(offset_x),
      u32::from(offset_y),
      self.cell_pixels,
    );
    let placement = Placement {
      uid: 0,
      key: image.key,
      id: command.placement,
      row: 0,
      col: 0,
      cols,
      rows,
      src,
      offset_x,
      offset_y,
      z: command.z,
      virtual_: command.unicode,
      cells,
      parent: None,
    };
    if command.is_relative() {
      if command.unicode {
        return Err("EINVAL:cannot create relative virtual placement");
      }
      if command.parent_id == 0 {
        return Err("ENOPARENT:parent placement not found");
      }
      let Some(parent_key) = self.images.key_of(command.parent_id) else {
        return Err("ENOPARENT:parent placement not found");
      };
      let (parent_uid, parent_pid) =
        self.active_grid().resolve_relative_parent(
          image.key,
          command.placement,
          parent_key,
          command.parent_placement,
        )?;
      let key = image.key;
      let id = command.placement;
      let grid = self.grid_mut();
      // Preserve the existing uid when replacing a numbered placement so
      // any relative children stay attached to it.
      let uid = if id != 0 {
        let existing = grid
          .placements()
          .iter()
          .find(|p| p.key == key && p.id == id)
          .map(|p| p.uid);
        grid.retain_placements(|p| !(p.key == key && p.id == id));
        existing.unwrap_or_else(fresh_placement_key)
      } else {
        fresh_placement_key()
      };
      grid.add_placement(Placement {
        uid,
        parent: Some(RelativeParent {
          uid: parent_uid,
          key: parent_key,
          placement: parent_pid,
          offset_cols: command.offset_cols,
          offset_rows: command.offset_rows,
        }),
        ..placement
      });
      return Ok(());
    }
    if command.unicode {
      // Replaces any placement with the same non-zero id, or an existing
      // virtual placement with id 0, preserving its uid for children.
      let grid = self.grid_mut();
      let existing = grid
        .placements()
        .iter()
        .find(|p| {
          if command.placement != 0 {
            p.key == image.key && p.id == command.placement
          } else {
            p.virtual_ && p.key == image.key && p.id == 0
          }
        })
        .map(|p| p.uid);
      grid.retain_placements(|p| {
        if command.placement != 0 {
          !(p.key == image.key && p.id == command.placement)
        } else {
          !(p.virtual_ && p.key == image.key && p.id == 0)
        }
      });
      grid.add_placement(Placement {
        uid: existing.unwrap_or_else(fresh_placement_key),
        ..placement
      });
      return Ok(());
    }
    let style = self.style_id();
    let grid = self.grid_mut();
    let size = grid.size();
    let pos = grid.pos();
    let mut row = pos.row;
    let col = pos.col.min(size.width - 1);
    // Look up any existing numbered placement before scrolling so scrolling
    // cannot drop it and prune its relative children before it is replaced.
    let key = image.key;
    let id = command.placement;
    let existing_uid = if id != 0 {
      grid
        .placements()
        .iter()
        .find(|p| p.key == key && p.id == id)
        .map(|p| p.uid)
    } else {
      None
    };
    if !command.cursor_stay {
      // Scroll so the image fits below the cursor, as far as it can.
      let need = (u32::from(row) + u32::from(rows))
        .saturating_sub(u32::from(size.height));
      let scroll = need.min(u32::from(row)) as u16;
      if scroll > 0 {
        // Temporarily detach the placement being moved and mark it virtual
        // so scroll_up cannot drop it or cascade-delete its descendants even
        // if its previous parent scrolls offscreen.
        if let Some(uid) = existing_uid
          && let Some(p) =
            grid.placements_mut().iter_mut().find(|p| p.uid == uid)
        {
          p.virtual_ = true;
          p.parent = None;
        }
        grid.scroll_up(scroll, style);
        row -= scroll;
      }
    }
    // A placement with the same id on this image is replaced, keeping its uid.
    let uid = if let Some(uid) = existing_uid {
      grid.retain_placements(|p| p.uid != uid);
      uid
    } else {
      fresh_placement_key()
    };
    grid.add_placement(Placement {
      uid,
      row: grid.row_base() + u64::from(row),
      col,
      ..placement
    });
    if !command.cursor_stay {
      let last_row = (u32::from(row) + u32::from(rows) - 1)
        .min(u32::from(size.height) - 1) as u16;
      let next_col = col.saturating_add(cols);
      grid.set_pos(Pos {
        row: last_row,
        col: next_col.min(size.width - 1),
      });
      if next_col >= size.width {
        grid.col_inc(1);
      }
    }
    Ok(())
  }

  fn graphics_delete(&mut self, command: Command) {
    let free = command.delete.is_ascii_uppercase();
    let what = command.delete.to_ascii_lowercase();
    if what == b'f' {
      let Some((target_id, _, _, _)) = self.resolve_image_meta(&command) else {
        return;
      };
      let control = if command.extra.is_empty() {
        format!("a=d,d={}", command.delete as char)
      } else {
        format!("a=d,{}", command.extra)
      };
      match self.images.delete_frame(target_id, free, control) {
        Ok(FrameDeleteOutcome::RemoveImage(key)) => {
          // Only an uppercase `F` gets here: like `I`, it frees the
          // children that go with the image's placements.
          self.grid.remove_placements(|p| p.key == key);
          self.alt_grid.remove_placements(|p| p.key == key);
          let dropped = self.take_dropped_images();
          self.free_unplaced_images(dropped, true);
        }
        Ok(FrameDeleteOutcome::DeletedFrame | FrameDeleteOutcome::Noop) => (),
        Err(error) => {
          let mut cmd = command;
          cmd.id = target_id;
          self.graphics_reply(&cmd, error);
          return;
        }
      }
      self.prune_evicted_images();
      return;
    }
    let cursor = self.grid().pos();
    let view_row_base = self.grid().row_base();
    let image_key =
      |screen: &Screen, id: u32| screen.images.get_ref(id).map(|i| i.key);
    let freed: Vec<crate::term::image::ImageKey> = match what {
      b'a' | 0 => {
        let size = self.grid().size();
        let screen_top = view_row_base as i64;
        let screen_bottom = screen_top + i64::from(size.height);
        let screen_width = i64::from(size.width);
        self.remove_placements_by_origin(|(r, c), p| {
          r + i64::from(p.rows.max(1)) > screen_top
            && r < screen_bottom
            && c + i64::from(p.cols.max(1)) > 0
            && c < screen_width
        })
      }
      b'i' | b'n' => {
        let key = if what == b'i' {
          image_key(self, command.id)
        } else {
          self.images.get_by_number_ref(command.number).map(|i| i.key)
        };
        let Some(key) = key else {
          return self.graphics_delete_reply(&command, what);
        };
        let pid = command.placement;
        let mut keys = self
          .grid_mut()
          .remove_placements(|p| p.key == key && (pid == 0 || p.id == pid));
        if !keys.contains(&key) {
          keys.push(key);
        }
        keys
      }
      b'c' => {
        let target_row = view_row_base as i64 + i64::from(cursor.row);
        let target_col = i64::from(cursor.col);
        self.remove_placements_by_origin(|(r, c), p| {
          r <= target_row
            && target_row < r + i64::from(p.rows)
            && c <= target_col
            && target_col < c + i64::from(p.cols)
        })
      }
      b'p' | b'q' => {
        let target_col = i64::from(command.x.saturating_sub(1));
        let target_row =
          view_row_base as i64 + i64::from(command.y.saturating_sub(1));
        let z = command.z;
        let with_z = what == b'q';
        self.remove_placements_by_origin(|(r, c), p| {
          r <= target_row
            && target_row < r + i64::from(p.rows)
            && c <= target_col
            && target_col < c + i64::from(p.cols)
            && (!with_z || p.z == z)
        })
      }
      b'r' => {
        let keys = self.images.keys_in_id_range(command.x, command.y);
        let mut removed =
          self.grid_mut().remove_placements(|p| keys.contains(&p.key));
        removed.extend(keys);
        removed
      }
      b'x' => {
        let target_col = i64::from(command.x.saturating_sub(1));
        self.remove_placements_by_origin(|(_, c), p| {
          c <= target_col && target_col < c + i64::from(p.cols)
        })
      }
      b'y' => {
        let target_row =
          view_row_base as i64 + i64::from(command.y.saturating_sub(1));
        self.remove_placements_by_origin(|(r, _), p| {
          r <= target_row && target_row < r + i64::from(p.rows)
        })
      }
      b'z' => {
        let z = command.z;
        self
          .grid_mut()
          .remove_placements(|p| !p.virtual_ && p.z == z)
      }
      _ => Vec::new(),
    };
    // An uppercase delete frees the data of the images it removed, and
    // of relative children that went with them, once nothing shows them.
    let mut freed = freed;
    if free {
      freed.append(&mut self.take_dropped_images());
    }
    self.free_unplaced_images(freed, free);
    self.free_dropped_images();
    self.graphics_delete_reply(&command, what);
  }

  /// Removes non-virtual placements whose resolved `(absolute_row, col)`
  /// origin matches `pred` (including relative children anchored to
  /// live virtual placements), cascading to relative children.
  fn remove_placements_by_origin(
    &mut self,
    mut pred: impl FnMut((i64, i64), &Placement) -> bool,
  ) -> Vec<crate::term::image::ImageKey> {
    let grid = self.active_grid();
    let has_relative = grid.placements().iter().any(|p| p.parent.is_some());
    let by_uid = if has_relative {
      grid.placement_index()
    } else {
      std::collections::HashMap::new()
    };
    let virtual_origins = if has_relative {
      grid.live_virtual_origins(&|id| self.images.key_of(id))
    } else {
      std::collections::HashMap::new()
    };
    let hits: Vec<bool> = grid
      .placements()
      .iter()
      .map(|p| {
        grid
          .placement_origin(p, &by_uid, &virtual_origins)
          .is_some_and(|pos| pred(pos, p))
      })
      .collect();
    let mut i = 0;
    self.grid_mut().remove_placements(|_| {
      let hit = hits[i];
      i += 1;
      hit
    })
  }

  /// Deletes are not answered unless asked.
  fn graphics_delete_reply(&mut self, command: &Command, what: u8) {
    if command.quiet == 0 && command.id != 0 && what == b'i' {
      self.graphics_reply(command, "OK");
    }
  }

  /// Animation (`a=a`) and compose (`a=c`) commands are kept with the
  /// image and replayed to terminals that animate.
  fn graphics_control(&mut self, mut command: Command) {
    let Some((target_id, target_frames, target_width, target_height)) =
      self.resolve_image_meta(&command)
    else {
      self.graphics_reply(&command, "ENOENT:no such image");
      return;
    };
    command.id = target_id;
    match command.action {
      b'a' => {
        if command.width > 3 {
          self.graphics_reply(&command, "EINVAL:invalid animation state");
          return;
        }
        if command.rows > target_frames || command.cols > target_frames {
          self.graphics_reply(&command, "ENOENT:no such frame");
          return;
        }
      }
      b'c' => {
        if command.rows == 0
          || command.rows > target_frames
          || command.cols == 0
          || command.cols > target_frames
        {
          self.graphics_reply(&command, "ENOENT:no such frame");
          return;
        }
        let img_w = u64::from(target_width);
        let img_h = u64::from(target_height);
        let rw = if command.w == 0 {
          img_w
        } else {
          u64::from(command.w)
        };
        let rh = if command.h == 0 {
          img_h
        } else {
          u64::from(command.h)
        };
        let sx = u64::from(command.off_x);
        let sy = u64::from(command.off_y);
        let dx = u64::from(command.x);
        let dy = u64::from(command.y);
        if sx.checked_add(rw).is_none_or(|end| end > img_w)
          || sy.checked_add(rh).is_none_or(|end| end > img_h)
          || dx.checked_add(rw).is_none_or(|end| end > img_w)
          || dy.checked_add(rh).is_none_or(|end| end > img_h)
        {
          self
            .graphics_reply(&command, "EINVAL:compose rectangle out of bounds");
          return;
        }
        if command.rows == command.cols
          && dx < sx + rw
          && sx < dx + rw
          && dy < sy + rh
          && sy < dy + rh
        {
          self
            .graphics_reply(&command, "EINVAL:overlapping compose rectangles");
          return;
        }
      }
      _ => (),
    }
    let control = if command.extra.is_empty() {
      format!("a={}", command.action as char)
    } else {
      format!("a={},{}", command.action as char, command.extra)
    };
    let result = self
      .images
      .append(target_id, AnimationCommand::Control(control));
    self.prune_evicted_images();
    self.graphics_reply(&command, result.err().unwrap_or("OK"));
  }
}

/// Validates (and, when `o=z`, decompresses to check) raw or PNG image
/// data, returning `(width, height, stored_zlib)`. Zlib-wrapped PNGs are
/// stored decompressed (`stored_zlib = false`) because Kitty requires `S`
/// for `f=100,o=z` and PNG data is already compressed internally.
pub(super) fn validate_image_data(
  format: Format,
  command: &Command,
  data: &mut Vec<u8>,
) -> Result<(u32, u32, bool), &'static str> {
  if command.zlib {
    let mut raw = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(
      data,
      MAX_IMAGE_BYTES,
    )
    .map_err(|err| match err.status {
      miniz_oxide::inflate::TINFLStatus::HasMoreOutput => {
        "EFBIG:image too large"
      }
      _ => "EINVAL:failed to decompress zlib data",
    })?;
    return match format {
      Format::Png => {
        let (w, h) = png::dimensions(&raw).ok_or("EINVAL:not a PNG")?;
        raw.shrink_to_fit();
        *data = raw;
        Ok((w, h, false))
      }
      Format::Rgb | Format::Rgba => {
        let expected = expected_raw_bytes(format, command)?;
        if raw.len() != expected {
          return Err("EINVAL:data size does not match");
        }
        Ok((command.width, command.height, true))
      }
    };
  }
  match format {
    Format::Png => {
      let (w, h) = png::dimensions(data).ok_or("EINVAL:not a PNG")?;
      Ok((w, h, false))
    }
    Format::Rgb | Format::Rgba => {
      let expected = expected_raw_bytes(format, command)?;
      // macOS rounds shared-memory objects up to the page size when `S`
      // is omitted; trim trailing padding and release excess capacity.
      if command.medium == b's' && command.size == 0 && data.len() > expected {
        data.truncate(expected);
        data.shrink_to_fit();
      }
      if data.len() != expected {
        return Err("EINVAL:data size does not match");
      }
      Ok((command.width, command.height, false))
    }
  }
}

fn expected_raw_bytes(
  format: Format,
  command: &Command,
) -> Result<usize, &'static str> {
  if command.width == 0 || command.height == 0 {
    return Err("EINVAL:missing image size");
  }
  let bpp = format.bytes_per_pixel().unwrap_or(4);
  let expected = (command.width as usize)
    .checked_mul(command.height as usize)
    .and_then(|pixels| pixels.checked_mul(bpp))
    .ok_or("EFBIG:image too large")?;
  if expected > MAX_IMAGE_BYTES {
    return Err("EFBIG:image too large");
  }
  Ok(expected)
}
