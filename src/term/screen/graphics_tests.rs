use std::sync::Arc;

use base64::Engine as _;

use super::*;
use crate::protocol::{Feature, TermCaps};
use crate::term::{
  Painter,
  image::{Format, SrcRect, placeholder},
};

fn screen(width: u16, height: u16) -> Screen {
  let mut s = Screen::new(Size { height, width }, 20);
  s.set_cell_pixels(10, 20);
  s
}

fn feed(screen: &mut Screen, bytes: &[u8]) -> Vec<Vec<u8>> {
  screen.process(bytes);
  let mut events = Vec::new();
  screen.take_events(&mut events);
  events
    .into_iter()
    .filter_map(|e| match e {
      VtEvent::Reply(bytes) => Some(bytes),
      _ => None,
    })
    .collect()
}

fn b64(data: &[u8]) -> String {
  base64::engine::general_purpose::STANDARD.encode(data)
}

/// A 2x1 RGB image: a red and a green pixel.
fn rgb_2x1() -> Vec<u8> {
  vec![255, 0, 0, 0, 255, 0]
}

#[test]
fn transmit_and_display_places_at_the_cursor() {
  let mut s = screen(20, 5);
  feed(&mut s, b"\x1b[2;3H");
  let replies = feed(
    &mut s,
    format!("\x1b_Ga=T,f=24,s=2,v=1,i=1;{}\x1b\\", b64(&rgb_2x1())).as_bytes(),
  );
  assert_eq!(replies, vec![b"\x1b_Gi=1;OK\x1b\\".to_vec()]);
  let image = s.images().get(1).unwrap();
  assert_eq!(image.data.format, Format::Rgb);
  assert_eq!((image.data.width, image.data.height), (2, 1));
  let frame = s.frame();
  assert_eq!(frame.placements.len(), 1);
  let p = &frame.placements[0];
  assert_eq!((p.row, p.col), (1, 2));
  // 2x1 pixels in 10x20 cells: one cell.
  assert_eq!((p.cols, p.rows), (1, 1));
  assert_eq!(
    p.src,
    SrcRect {
      x: 0,
      y: 0,
      w: 2,
      h: 1
    }
  );
  assert!(frame.images.contains_key(&p.key));
  // The cursor moved past the image.
  assert_eq!(s.cursor_position(), (1, 3));

  // Sized in cells, placed again by id, the cursor staying put.
  let replies =
    feed(&mut s, b"\x1b[4;1H\x1b_Ga=p,i=1,c=4,r=2,p=9,C=1,q=1\x1b\\");
  assert!(replies.is_empty(), "q=1 suppresses OK");
  let frame = s.frame();
  assert_eq!(frame.placements.len(), 2);
  let p = &frame.placements[1];
  assert_eq!((p.row, p.col, p.cols, p.rows), (3, 0, 4, 2));
  assert_eq!(s.cursor_position(), (3, 0));
}

#[test]
fn chunked_transmission_replies_once() {
  let mut s = screen(10, 3);
  let data = b64(&rgb_2x1());
  let (first, second) = data.split_at(4);
  let replies = feed(
    &mut s,
    format!("\x1b_Ga=t,f=24,s=2,v=1,i=5,m=1;{first}\x1b\\").as_bytes(),
  );
  assert!(replies.is_empty());
  assert!(s.images().get(5).is_none());
  let replies = feed(&mut s, format!("\x1b_Gm=0;{second}\x1b\\").as_bytes());
  assert_eq!(replies, vec![b"\x1b_Gi=5;OK\x1b\\".to_vec()]);
  assert!(s.images().get(5).is_some());
  assert!(s.frame().placements.is_empty(), "a=t does not display");
}

#[test]
fn queries_numbers_and_errors() {
  let mut s = screen(10, 3);
  let replies = feed(
    &mut s,
    format!("\x1b_Ga=q,f=24,s=2,v=1,i=31;{}\x1b\\", b64(&rgb_2x1())).as_bytes(),
  );
  assert_eq!(replies, vec![b"\x1b_Gi=31;OK\x1b\\".to_vec()]);
  assert!(s.images().get(31).is_none());

  let replies = feed(&mut s, b"\x1b_Ga=p,i=77\x1b\\");
  assert_eq!(
    replies,
    vec![b"\x1b_Gi=77;ENOENT:no such image\x1b\\".to_vec()]
  );
  let replies = feed(
    &mut s,
    format!("\x1b_Ga=t,f=24,s=3,v=1,i=2;{}\x1b\\", b64(&rgb_2x1())).as_bytes(),
  );
  assert_eq!(
    replies,
    vec![b"\x1b_Gi=2;EINVAL:data size does not match\x1b\\".to_vec()]
  );
  // By number: the terminal picks the id and says it.
  let replies = feed(
    &mut s,
    format!("\x1b_Ga=t,f=24,s=2,v=1,I=4;{}\x1b\\", b64(&rgb_2x1())).as_bytes(),
  );
  let reply = String::from_utf8(replies[0].clone()).unwrap();
  assert!(reply.starts_with("\x1b_Gi="), "{reply:?}");
  assert!(reply.contains(",I=4;OK"), "{reply:?}");
  let replies = feed(&mut s, b"\x1b_Ga=p,I=4,q=1\x1b\\");
  assert!(replies.is_empty());
  assert_eq!(s.frame().placements.len(), 1);

  // A PNG header is enough to size a PNG.
  let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
  png.extend_from_slice(&13u32.to_be_bytes());
  png.extend_from_slice(b"IHDR");
  png.extend_from_slice(&30u32.to_be_bytes());
  png.extend_from_slice(&40u32.to_be_bytes());
  png.extend_from_slice(&[8, 6, 0, 0, 0]);
  let replies = feed(
    &mut s,
    format!("\x1b_Ga=T,f=100,i=8;{}\x1b\\", b64(&png)).as_bytes(),
  );
  assert_eq!(replies, vec![b"\x1b_Gi=8;OK\x1b\\".to_vec()]);
  let image = s.images().get(8).unwrap();
  assert_eq!((image.data.width, image.data.height), (30, 40));
  let p = s.frame().placements.last().cloned().unwrap();
  assert_eq!((p.cols, p.rows), (3, 2));
}

#[test]
fn deletions() {
  let mut s = screen(20, 6);
  let data = b64(&rgb_2x1());
  feed(
    &mut s,
    format!("\x1b_Ga=T,f=24,s=2,v=1,i=1,p=1,q=2;{data}\x1b\\").as_bytes(),
  );
  feed(
    &mut s,
    format!("\x1b[3;5H\x1b_Ga=T,f=24,s=2,v=1,i=2,q=2;{data}\x1b\\").as_bytes(),
  );
  assert_eq!(s.frame().placements.len(), 2);
  // At a cell.
  feed(&mut s, b"\x1b_Ga=d,d=p,x=5,y=3\x1b\\");
  assert_eq!(s.frame().placements.len(), 1);
  assert!(s.images().get(2).is_some(), "lowercase keeps the data");
  // By id, freeing it.
  feed(&mut s, b"\x1b_Ga=d,d=I,i=1\x1b\\");
  assert!(s.frame().placements.is_empty());
  assert!(s.images().get(1).is_none());
  // Everything.
  feed(
    &mut s,
    format!("\x1b_Ga=T,f=24,s=2,v=1,i=3,q=2;{data}\x1b\\").as_bytes(),
  );
  feed(&mut s, b"\x1b_Ga=d,d=A\x1b\\");
  assert!(s.frame().placements.is_empty());
  assert!(s.images().get(3).is_none());
  // Clearing the screen takes the images with it; the data stays.
  feed(
    &mut s,
    format!("\x1b_Ga=T,f=24,s=2,v=1,i=4,q=2;{data}\x1b\\").as_bytes(),
  );
  feed(&mut s, b"\x1b[2J");
  assert!(s.frame().placements.is_empty());
  assert!(s.images().get(4).is_some());
}

#[test]
fn placements_scroll_with_their_rows() {
  let mut s = screen(10, 3);
  let data = b64(&rgb_2x1());
  feed(
    &mut s,
    format!("\x1b[2;1H\x1b_Ga=T,f=24,s=2,v=1,i=1,q=2;{data}\x1b\\").as_bytes(),
  );
  assert_eq!(s.frame().placements[0].row, 1);
  feed(&mut s, b"\x1b[3;1H\r\n");
  assert_eq!(s.frame().placements[0].row, 0);
  feed(&mut s, b"\r\n");
  // Off the top, but in history: back when scrolled back.
  assert!(s.frame().placements.is_empty());
  s.scroll_screen_up(1);
  assert_eq!(s.frame().placements[0].row, 0);
  s.set_scrollback(0);
  // An image taller than the room below the cursor scrolls to fit.
  feed(&mut s, b"\x1b[3;1H");
  feed(
    &mut s,
    format!("\x1b_Ga=T,f=24,s=2,v=1,i=2,r=2,q=2;{data}\x1b\\").as_bytes(),
  );
  let frame = s.frame();
  let p = frame.placements.iter().find(|p| p.rows == 2).unwrap();
  assert_eq!(p.row, 1);
}

#[test]
fn tall_images_scroll_as_far_as_they_can() {
  let mut s = screen(10, 3);
  let data = b64(&rgb_2x1());
  feed(&mut s, b"\x1b[2;1H");
  feed(
    &mut s,
    format!("\x1b_Ga=T,f=24,s=2,v=1,i=1,r=65535,q=2;{data}\x1b\\").as_bytes(),
  );
  let frame = s.frame();
  assert_eq!(frame.placements.len(), 1);
  assert_eq!(frame.placements[0].row, 0);
  // The cursor lands on the last row, after the (huge) image.
  assert_eq!(s.cursor_position().0, 2);
}

/// Yazi's way: one image id, placeholders, `a=d,d=A` before the next.
#[test]
fn replacing_a_placeholder_image_frees_the_old_one() {
  let mut s = screen(20, 6);
  let data = b64(&rgb_2x1());
  let marks = "\u{305}\u{305}";
  let put = |s: &mut Screen, phase: u8| {
    // Chunked, as yazi sends it.
    let bytes = rgb_2x1()
      .iter()
      .map(|b| b.wrapping_add(phase))
      .collect::<Vec<_>>();
    let payload = b64(&bytes);
    let (head, tail) = payload.split_at(4);
    feed(
      s,
      format!(
        "\x1b_Gq=2,a=T,C=1,U=1,f=24,s=2,v=1,i=84171,m=1;{head}\x1b\\\x1b_Gq=2,m=0;{tail}\x1b\\"
      )
      .as_bytes(),
    );
    // The image id in the 24-bit foreground: 84171 = 1, 72, 203.
    feed(
      s,
      format!("\x1b[2;2H\x1b[38;2;1;72;203m\u{10EEEE}{marks}\x1b[m").as_bytes(),
    );
  };
  let _ = data;
  put(&mut s, 0);
  let first = s.frame();
  assert_eq!(first.placements.len(), 1);
  assert_eq!(first.images.len(), 1);
  let old_key = first.placements[0].key;
  // Erase, then the next image under the same id, in one chunk.
  feed(&mut s, b"\x1b_Gq=2,a=d,d=A\x1b\\");
  put(&mut s, 1);
  let second = s.frame();
  assert_eq!(second.images.len(), 1, "the erased image is freed");
  assert_eq!(second.placements.len(), 1);
  assert_ne!(second.placements[0].key, old_key);
  // The painter deletes the old one on the client.
  let mut painter = Painter::new(TermCaps::full().without(Feature::Sync));
  let mut out = Vec::new();
  painter.paint(&mut out, &Arc::new(first));
  out.clear();
  painter.paint(&mut out, &Arc::new(second));
  let text = String::from_utf8_lossy(&out);
  assert!(text.contains("a=d,d=i"), "old placement deleted: {text:?}");
  assert!(text.contains("a=d,d=I"), "old image freed: {text:?}");
}

#[test]
fn placeholders_draw_virtual_placements() {
  let mut s = screen(10, 4);
  let data = b64(&rgb_2x1());
  feed(
    &mut s,
    format!("\x1b_Ga=T,U=1,f=24,s=2,v=1,i=1,c=4,r=2,q=2;{data}\x1b\\")
      .as_bytes(),
  );
  assert!(
    s.frame().placements.is_empty(),
    "virtual placements show through cells"
  );
  // Two rows of four placeholder cells, image id 1 in the foreground.
  let (r0, r1) = (placeholder::mark(0).unwrap(), placeholder::mark(1).unwrap());
  let cols: Vec<char> = (0..4).map(|c| placeholder::mark(c).unwrap()).collect();
  let mut text = String::from("\x1b[38;5;1m");
  for row_mark in [r0, r1] {
    for col_mark in &cols {
      text.push('\u{10EEEE}');
      text.push(row_mark);
      text.push(*col_mark);
    }
    text.push_str("\r\n");
  }
  feed(&mut s, text.as_bytes());
  let frame = s.frame();
  assert_eq!(frame.placements.len(), 1, "{:?}", frame.placements);
  let p = &frame.placements[0];
  assert_eq!((p.row, p.col, p.cols, p.rows), (0, 0, 4, 2));
  assert_eq!(
    p.src,
    SrcRect {
      x: 0,
      y: 0,
      w: 2,
      h: 1
    }
  );
  // A placeholder without marks continues the one to its left.
  let mut s = screen(10, 4);
  feed(
    &mut s,
    format!("\x1b_Ga=T,U=1,f=24,s=2,v=1,i=1,c=3,r=1,q=2;{data}\x1b\\")
      .as_bytes(),
  );
  feed(
    &mut s,
    "\x1b[38;5;1m\u{10EEEE}\u{305}\u{305}\u{10EEEE}\u{10EEEE}".as_bytes(),
  );
  let frame = s.frame();
  assert_eq!(frame.placements.len(), 1);
  assert_eq!(frame.placements[0].cols, 3);
  // Text cells and the cursor are untouched by the image layer.
  assert_eq!(s.cursor_position(), (0, 3));
}

/// A sixel image is drawn into its cells: a program erases it by writing
/// over them, and nothing else does.
#[test]
fn sixel_images_go_with_their_cells() {
  let mut s = screen(20, 6);
  // A 2x1 sixel: one row of two pixels, so a one-cell placement.
  let sixel = "\x1bP0;0;0q\"1;1;2;1#0;2;100;0;0#0~~\x1b\\";
  feed(&mut s, format!("\x1b[2;3H{sixel}").as_bytes());
  let first = s.frame();
  assert_eq!(first.placements.len(), 1);
  assert_eq!(s.images().len(), 1);
  let (row, col) = (first.placements[0].row, first.placements[0].col);
  assert_eq!((row, col), (1, 2));
  // Text elsewhere on the row leaves it; the cursor is below the image.
  feed(&mut s, b"\x1b[2;10Hhello");
  assert_eq!(s.frame().placements.len(), 1);
  // Writing over its cells erases it, and frees the pixels.
  feed(&mut s, b"\x1b[2;3H ");
  let after = s.frame();
  assert!(after.placements.is_empty());
  assert_eq!(s.images().len(), 0);
  // The client is told to drop it.
  let mut painter = Painter::new(TermCaps::full().without(Feature::Sync));
  let mut out = Vec::new();
  painter.paint(&mut out, &Arc::new(first));
  assert!(String::from_utf8_lossy(&out).contains("a=p,"));
  out.clear();
  painter.paint(&mut out, &Arc::new(after));
  let text = String::from_utf8_lossy(&out);
  assert!(text.contains("a=d,d=i"), "{text:?}");
  assert!(text.contains("a=d,d=I"), "{text:?}");
  // A kitty placement is not erased by text; only deletes remove it.
  let data = b64(&rgb_2x1());
  feed(
    &mut s,
    format!("\x1b[4;1H\x1b_Ga=T,f=24,s=2,v=1,i=1,q=2;{data}\x1b\\").as_bytes(),
  );
  feed(&mut s, b"\x1b[4;1Hxx");
  assert_eq!(s.frame().placements.len(), 1);
}

#[test]
fn sixel_images_land_in_the_store() {
  let mut s = screen(10, 4);
  feed(&mut s, b"\x1b[2;2H\x1bP0;1;0q\"1;1;2;6#1~~\x1b\\");
  let frame = s.frame();
  assert_eq!(frame.placements.len(), 1);
  let p = &frame.placements[0];
  assert_eq!((p.row, p.col), (1, 1));
  let image = frame.images.get(&p.key).unwrap();
  assert_eq!(image.data.format, Format::Rgba);
  assert_eq!((image.data.width, image.data.height), (2, 6));
  assert_eq!(s.cursor_position(), (2, 0));
}

#[test]
fn painter_sends_images_once_and_tracks_placements() {
  let mut s = screen(10, 3);
  let data = b64(&rgb_2x1());
  feed(
    &mut s,
    format!("\x1b[2;1H\x1b_Ga=T,f=24,s=2,v=1,i=1,q=2;{data}\x1b\\").as_bytes(),
  );
  let mut painter = Painter::new(TermCaps::full().without(Feature::Sync));
  let mut out = Vec::new();
  painter.paint(&mut out, &Arc::new(s.frame()));
  let text = String::from_utf8_lossy(&out);
  assert!(
    text.contains("\x1b_Ga=t,q=2,i=1073741824,f=24,s=2,v=1,m=0;"),
    "{text:?}"
  );
  assert!(text.contains("\x1b[2;1H\x1b_Ga=p,q=2,C=1,i=1073741824,p=1,x=0,y=0,w=2,h=1,c=1,r=1,X=0,Y=0,z=0\x1b\\"), "{text:?}");
  // Nothing changed: nothing sent.
  out.clear();
  painter.paint(&mut out, &Arc::new(s.frame()));
  assert_eq!(out, b"");
  // The placement moves: deleted and placed again, the image kept.
  feed(&mut s, b"\x1b[3;1H\r\n");
  out.clear();
  painter.paint(&mut out, &Arc::new(s.frame()));
  let text = String::from_utf8_lossy(&out);
  assert!(text.contains("a=d,d=i,q=2,i=1073741824,p=1"), "{text:?}");
  assert!(!text.contains("a=t,"), "{text:?}");
  assert!(text.contains("a=p,q=2,C=1,i=1073741824,p=2"), "{text:?}");
  // The image goes: freed on the terminal.
  feed(&mut s, b"\x1b_Ga=d,d=I,i=1\x1b\\");
  out.clear();
  painter.paint(&mut out, &Arc::new(s.frame()));
  let text = String::from_utf8_lossy(&out);
  assert!(text.contains("a=d,d=I,q=2,i=1073741824"), "{text:?}");
  // A terminal without graphics gets no image commands at all.
  let mut plain = Painter::new(TermCaps::default());
  feed(
    &mut s,
    format!("\x1b_Ga=T,f=24,s=2,v=1,i=2,q=2;{data}\x1b\\").as_bytes(),
  );
  out.clear();
  plain.paint(&mut out, &Arc::new(s.frame()));
  assert!(!out.windows(3).any(|w| w == b"\x1b_G"));
}

#[test]
fn composed_frames_carry_clipped_images() {
  use crate::console::ui_term::render_frame;
  use crate::term::{Grid, Palette, grid::Rect};
  let mut s = screen(10, 3);
  let data = b64(&rgb_2x1());
  feed(
    &mut s,
    format!("\x1b_Ga=T,f=24,s=2,v=1,i=1,c=6,r=2,q=2;{data}\x1b\\").as_bytes(),
  );
  let frame = s.frame();
  let mut grid = Grid::new(
    Size {
      width: 20,
      height: 10,
    },
    0,
  );
  // A pane four columns wide at (5, 2): the image is cut to it.
  render_frame(&frame, Rect::new(5, 2, 4, 3), &mut grid, &Palette::dark());
  let composed = crate::term::Frame::of_grid(&grid);
  assert_eq!(composed.placements.len(), 1);
  let p = &composed.placements[0];
  assert_eq!((p.row, p.col, p.cols, p.rows), (2, 5, 4, 2));
  assert_eq!(p.src.w, 1, "two thirds of two pixels, at least one");
  assert!(composed.images.contains_key(&p.key));
}

#[test]
fn images_survive_a_snapshot() {
  let mut s = screen(10, 4);
  let data = b64(&rgb_2x1());
  feed(
    &mut s,
    format!("\x1b[2;2H\x1b_Ga=T,f=24,s=2,v=1,i=1,p=3,c=2,r=1,q=2;{data}\x1b\\")
      .as_bytes(),
  );
  feed(
    &mut s,
    format!("\x1b_Ga=T,U=1,f=24,s=2,v=1,i=2,c=1,r=1,q=2;{data}\x1b\\")
      .as_bytes(),
  );
  feed(
    &mut s,
    "\x1b[3;1H\x1b[38;5;2m\u{10EEEE}\u{305}\u{305}".as_bytes(),
  );
  let before = s.frame();
  let json = serde_json::to_vec(&s.snapshot()).unwrap();
  let decoded = serde_json::from_slice(&json).unwrap();
  let restored = Screen::from_snapshot(&decoded).unwrap();
  let after = restored.frame();
  assert_eq!(after.placements.len(), before.placements.len());
  assert_eq!(after.placements.len(), 2);
  for (a, b) in before.placements.iter().zip(after.placements.iter()) {
    assert_eq!(
      (a.row, a.col, a.cols, a.rows, a.src),
      (b.row, b.col, b.cols, b.rows, b.src)
    );
    assert!(after.images.contains_key(&b.key));
  }
  assert_eq!(restored.images().len(), 2);
  assert_eq!(restored.images().get(1).unwrap().data.bytes, rgb_2x1());
}

#[test]
fn animation_edits_and_compositions_replay_in_arrival_order() {
  let base = b"\x1b_Ga=T,f=24,s=1,v=1,i=1,q=2;AAAA\x1b\\";
  let updates = b"\x1b_Ga=f,f=24,s=1,v=1,i=1,q=2;/wAA\x1b\\\x1b_Ga=c,i=1,r=2,c=1,C=1,q=2\x1b\\\x1b_Ga=f,f=24,s=1,v=1,i=1,r=2,q=2;AP8A\x1b\\";
  let assert_order = |out: &[u8]| {
    let text = String::from_utf8_lossy(out);
    let red = text.find("/wAA").unwrap();
    let copy = text.find("a=c").unwrap();
    let green = text.find("AP8A").unwrap();
    // Copy frame 2's red pixels to frame 1 before frame 2 turns green.
    assert!(red < copy && copy < green, "{text:?}");
  };
  // A newly attached client and an existing client receiving a batch.
  for attached in [false, true] {
    let mut s = screen(10, 3);
    feed(&mut s, base);
    let mut painter = Painter::new(TermCaps::full());
    let mut out = Vec::new();
    if attached {
      painter.paint(&mut out, &Arc::new(s.frame()));
      out.clear();
    }
    feed(&mut s, updates);
    painter.paint(&mut out, &Arc::new(s.frame()));
    assert_order(&out);
    out.clear();
    painter.paint(&mut out, &Arc::new(s.frame()));
    assert!(out.is_empty(), "commands must not be replayed twice");

    let json = serde_json::to_vec(&s.snapshot()).unwrap();
    let decoded = serde_json::from_slice(&json).unwrap();
    let restored = Screen::from_snapshot(&decoded).unwrap();
    assert_eq!(
      s.images().get(1).unwrap().commands,
      restored.images().get(1).unwrap().commands
    );
    let mut resumed = Painter::new(TermCaps::full());
    resumed.paint(&mut out, &Arc::new(restored.frame()));
    assert_order(&out);
  }
}

#[test]
fn animation_snapshots_accept_legacy_order_and_reject_missing_commands() {
  let mut s = screen(10, 3);
  feed(&mut s, b"\x1b_Ga=T,f=24,s=1,v=1,i=1,q=2;AAAA\x1b\\\x1b_Ga=f,f=24,s=1,v=1,i=1,q=2;/wAA\x1b\\\x1b_Ga=a,i=1,s=3,q=2\x1b\\");
  let saved = s.snapshot();
  assert!(saved.images[0].order.is_empty());
  let json = serde_json::to_value(&saved).unwrap();
  assert!(json["images"][0].get("order").is_none());
  let restored =
    Screen::from_snapshot(&serde_json::from_value(json).unwrap()).unwrap();
  assert_eq!(
    s.images().get(1).unwrap().commands,
    restored.images().get(1).unwrap().commands
  );

  feed(&mut s, b"\x1b_Ga=f,f=24,s=1,v=1,i=1,r=2,q=2;AP8A\x1b\\");
  let mut saved = s.snapshot();
  saved.images[0].order.pop();
  assert!(Screen::from_snapshot(&saved).is_err());
}

#[test]
fn relative_placements_follow_parent_scroll_virtual_and_cascade_delete() {
  let mut s = screen(20, 8);
  let data = b64(&rgb_2x1());
  // Parent image at row 3, col 5 (1-based: 4;6).
  feed(
    &mut s,
    format!(
      "\x1b[4;6H\x1b_Ga=T,f=24,s=2,v=1,i=1,p=10,c=2,r=2,q=2;{data}\x1b\\"
    )
    .as_bytes(),
  );
  // Child image transmitted separately, placed relative to (1, 10) at H=-2, V=-1.
  feed(
    &mut s,
    format!("\x1b_Ga=t,f=24,s=2,v=1,i=2,q=2;{data}\x1b\\").as_bytes(),
  );
  feed(&mut s, b"\x1b[1;1H");
  let replies = feed(
    &mut s,
    b"\x1b_Ga=p,i=2,p=20,P=1,Q=10,H=-2,V=-1,c=3,r=1\x1b\\",
  );
  assert_eq!(replies, vec![b"\x1b_Gi=2,p=20;OK\x1b\\".to_vec()]);
  // Relative placements do not move the cursor.
  assert_eq!(s.cursor_position(), (0, 0));

  let frame = s.frame();
  assert_eq!(frame.placements.len(), 2);
  let child = frame
    .placements
    .iter()
    .find(|p| p.key == s.images().key_of(2).unwrap())
    .unwrap();
  // Parent at (3, 5) + (-1, -2) = (2, 3).
  assert_eq!((child.row, child.col, child.cols, child.rows), (2, 3, 3, 1));

  // Scrolling moves both parent and child together.
  feed(&mut s, b"\x1b[8;1H\r\n");
  let frame = s.frame();
  let child = frame
    .placements
    .iter()
    .find(|p| p.key == s.images().key_of(2).unwrap())
    .unwrap();
  assert_eq!((child.row, child.col), (1, 3));

  // Snapshot preserves relative placements.
  let json = serde_json::to_vec(&s.snapshot()).unwrap();
  let restored =
    Screen::from_snapshot(&serde_json::from_slice(&json).unwrap()).unwrap();
  let rf = restored.frame();
  assert_eq!(rf.placements.len(), 2);
  let rchild = rf
    .placements
    .iter()
    .find(|p| p.key == restored.images().key_of(2).unwrap())
    .unwrap();
  assert_eq!(
    (rchild.row, rchild.col, rchild.cols, rchild.rows),
    (1, 3, 3, 1)
  );

  // Deleting parent cascades to child and frees child image when uppercase.
  feed(&mut s, b"\x1b_Ga=d,d=I,i=1,p=10\x1b\\");
  assert!(s.frame().placements.is_empty());
  assert!(s.images().get(1).is_none());
  assert!(s.images().get(2).is_none());
}

#[test]
fn relative_placements_clip_negative_coords_and_track_virtual_parent() {
  let mut s = screen(10, 5);
  let data = b64(&rgb_2x1());
  // Virtual parent (i=1, p=1) with 2x2 cells.
  feed(
    &mut s,
    format!("\x1b_Ga=T,U=1,f=24,s=2,v=1,i=1,p=1,c=2,r=2,q=2;{data}\x1b\\")
      .as_bytes(),
  );
  // Child relative to virtual parent at H=-1, V=1, width 4 cells (image 4x2 px).
  let rgb4x2 = vec![10u8; 4 * 2 * 3];
  feed(
    &mut s,
    format!(
      "\x1b_Ga=T,f=24,s=4,v=2,i=2,p=2,P=1,Q=1,H=-1,V=1,c=4,r=1,q=2;{}\x1b\\",
      b64(&rgb4x2)
    )
    .as_bytes(),
  );
  // Virtual parent has no placeholders yet -> neither is shown.
  assert!(s.frame().placements.is_empty());
  // Place virtual parent's (0, 0) cell at screen (row=1, col=0) with ul=1 (p=1).
  feed(
    &mut s,
    "\x1b[2;1H\x1b[38;5;1;58:5:1m\u{10EEEE}\u{305}\u{305}\x1b[m".as_bytes(),
  );
  let frame = s.frame();
  assert_eq!(frame.placements.len(), 2);
  let child = frame
    .placements
    .iter()
    .find(|p| p.key == s.images().key_of(2).unwrap())
    .unwrap();
  // Parent origin (1, 0) + (V=1, H=-1) = (2, -1); left 1 col clipped -> col=0, cols=3, src.x=1, src.w=3.
  assert_eq!((child.row, child.col, child.cols, child.rows), (2, 0, 3, 1));
  assert_eq!(
    child.src,
    SrcRect {
      x: 1,
      y: 0,
      w: 3,
      h: 2
    }
  );

  // Positional delete hits the visible virtual-anchored child while keeping
  // the virtual parent itself intact.
  feed(&mut s, b"\x1b_Ga=d,d=p,x=1,y=3\x1b\\");
  let frame = s.frame();
  assert_eq!(frame.placements.len(), 1);
  assert_eq!(frame.placements[0].key, s.images().key_of(1).unwrap());

  // When a virtual parent appears twice on screen, a relative child resolves
  // to ONE placement using (min_y, min_x) of all placeholder instances.
  let mut s = screen(20, 8);
  feed(
    &mut s,
    format!("\x1b_Ga=T,U=1,f=24,s=2,v=1,i=1,p=1,c=2,r=1,q=2;{data}\x1b\\")
      .as_bytes(),
  );
  feed(
    &mut s,
    format!(
      "\x1b_Ga=T,f=24,s=2,v=1,i=2,p=2,P=1,Q=1,H=1,V=1,c=1,r=1,q=2;{data}\x1b\\"
    )
    .as_bytes(),
  );
  // Instance A at (row=1, col=6), instance B at (row=4, col=2).
  feed(
    &mut s,
    "\x1b[2;7H\x1b[38;5;1;58:5:1m\u{10EEEE}\u{305}\u{305}\x1b[m\
     \x1b[5;3H\x1b[38;5;1;58:5:1m\u{10EEEE}\u{305}\u{305}\x1b[m"
      .as_bytes(),
  );
  let frame = s.frame();
  let child_key = s.images().key_of(2).unwrap();
  let children: Vec<_> = frame
    .placements
    .iter()
    .filter(|p| p.key == child_key)
    .collect();
  assert_eq!(children.len(), 1, "one relative child for virtual parent");
  // min_y = min(1, 4) = 1, min_x = min(6, 2) = 2; + (V=1, H=1) = (2, 3).
  assert_eq!((children[0].row, children[0].col), (2, 3));
}

#[test]
fn relative_placement_errors_enoparent_ecycle_etoodeep_and_virtual() {
  let mut s = screen(20, 6);
  let data = b64(&rgb_2x1());
  // Missing parent -> ENOPARENT.
  let replies = feed(
    &mut s,
    format!("\x1b_Ga=T,f=24,s=2,v=1,i=1,p=1,P=99,Q=1;{data}\x1b\\").as_bytes(),
  );
  assert!(
    String::from_utf8_lossy(&replies[0]).contains("ENOPARENT"),
    "{replies:?}"
  );
  // Virtual + relative -> EINVAL.
  feed(&mut s, b"\x1b_Ga=p,i=1,p=1,q=2\x1b\\");
  let replies = feed(&mut s, b"\x1b_Ga=p,i=1,p=2,U=1,P=1,Q=1\x1b\\");
  assert!(
    String::from_utf8_lossy(&replies[0]).contains("EINVAL"),
    "{replies:?}"
  );
  // Direct self-cycle -> ECYCLE.
  let replies = feed(&mut s, b"\x1b_Ga=p,i=1,p=1,P=1,Q=1\x1b\\");
  assert!(
    String::from_utf8_lossy(&replies[0]).contains("ECYCLE"),
    "{replies:?}"
  );
  // Indirect cycle: p=2 -> p=1, then try p=1 -> p=2 -> ECYCLE.
  let replies = feed(&mut s, b"\x1b_Ga=p,i=1,p=2,P=1,Q=1\x1b\\");
  assert_eq!(replies, vec![b"\x1b_Gi=1,p=2;OK\x1b\\".to_vec()]);
  let replies = feed(&mut s, b"\x1b_Ga=p,i=1,p=1,P=1,Q=2\x1b\\");
  assert!(
    String::from_utf8_lossy(&replies[0]).contains("ECYCLE"),
    "{replies:?}"
  );
  // Depth limit: chain of 8 relative hops succeeds, 9th fails with ETOODEEP.
  for p in 3..=9u32 {
    let replies = feed(
      &mut s,
      format!("\x1b_Ga=p,i=1,p={p},P=1,Q={}\x1b\\", p - 1).as_bytes(),
    );
    assert_eq!(
      replies,
      vec![format!("\x1b_Gi=1,p={p};OK\x1b\\").into_bytes()]
    );
  }
  let replies = feed(&mut s, b"\x1b_Ga=p,i=1,p=10,P=1,Q=9\x1b\\");
  assert!(
    String::from_utf8_lossy(&replies[0]).contains("ETOODEEP"),
    "{replies:?}"
  );
}

#[test]
fn animation_frame_replies_image_numbers_empty_frames_and_delete_frames() {
  let mut s = screen(10, 4);
  // Transmit base image by number I=7.
  let replies = feed(&mut s, b"\x1b_Ga=T,f=24,s=1,v=1,I=7;AAAA\x1b\\");
  let reply = String::from_utf8(replies[0].clone()).unwrap();
  assert!(reply.contains("I=7;OK"), "{reply:?}");
  let id = s.images().get_by_number(7).unwrap().id;
  let initial_ptr = Arc::as_ptr(&s.images().get(id).unwrap());

  // Explicitly numbered creation a=f,r=2 immediately after root image succeeds
  // and mutates the image in place when unshared.
  let replies = feed(&mut s, b"\x1b_Ga=f,f=24,s=1,v=1,I=7,r=2;/wAA\x1b\\");
  assert_eq!(
    replies,
    vec![format!("\x1b_Gi={id},I=7,r=2;OK\x1b\\").into_bytes()]
  );
  assert_eq!(s.images().get_ref(id).unwrap().frames, 2);
  assert_eq!(
    Arc::as_ptr(&s.images().get(id).unwrap()),
    initial_ptr,
    "unshared image should not clone its command history"
  );

  // Append frame 3 implicitly.
  let replies = feed(&mut s, b"\x1b_Ga=f,f=24,s=1,v=1,I=7;AP8A\x1b\\");
  assert_eq!(
    replies,
    vec![format!("\x1b_Gi={id},I=7,r=3;OK\x1b\\").into_bytes()]
  );
  assert_eq!(s.images().get_ref(id).unwrap().frames, 3);

  // Gap-only a=f edit translates into an a=a control so Kitty applies it.
  let replies = feed(&mut s, b"\x1b_Ga=f,I=7,r=2,z=50\x1b\\");
  assert_eq!(
    replies,
    vec![format!("\x1b_Gi={id},I=7,r=2;OK\x1b\\").into_bytes()]
  );

  // Unsupported empty a=f creation is rejected without incrementing frames.
  let replies = feed(&mut s, b"\x1b_Ga=f,I=7,Y=255\x1b\\");
  assert!(
    String::from_utf8_lossy(&replies[0]).contains("EINVAL"),
    "{replies:?}"
  );
  assert_eq!(s.images().get_ref(id).unwrap().frames, 3);

  // Gap-only edit on non-existent frame -> ENOENT.
  let replies = feed(&mut s, b"\x1b_Ga=f,I=7,r=9,z=50\x1b\\");
  assert!(
    String::from_utf8_lossy(&replies[0]).contains("ENOENT"),
    "{replies:?}"
  );

  // Animation control by I=7: invalid state -> EINVAL, valid -> OK.
  let replies = feed(&mut s, b"\x1b_Ga=a,I=7,s=9\x1b\\");
  assert!(
    String::from_utf8_lossy(&replies[0]).contains("EINVAL"),
    "{replies:?}"
  );
  let replies = feed(&mut s, b"\x1b_Ga=a,I=7,s=3\x1b\\");
  assert_eq!(
    replies,
    vec![format!("\x1b_Gi={id},I=7;OK\x1b\\").into_bytes()]
  );

  // Compose validation: overlapping same frame and out-of-bounds rects -> EINVAL.
  for bad in [
    &b"\x1b_Ga=c,I=7,r=1,c=1\x1b\\"[..],
    b"\x1b_Ga=c,I=7,r=1,c=2,x=1,w=1,h=1\x1b\\",
    b"\x1b_Ga=c,I=7,r=1,c=2,X=1,w=1,h=1\x1b\\",
    b"\x1b_Ga=c,I=7,r=1,c=2,x=4294967295,w=1,h=1\x1b\\",
  ] {
    let replies = feed(&mut s, bad);
    assert!(
      String::from_utf8_lossy(&replies[0]).contains("EINVAL"),
      "{bad:?} -> {replies:?}"
    );
  }
  let replies = feed(&mut s, b"\x1b_Ga=c,I=7,r=2,c=1\x1b\\");
  assert_eq!(
    replies,
    vec![format!("\x1b_Gi={id},I=7;OK\x1b\\").into_bytes()]
  );

  // Paint to client: gap-only edit was emitted as a=a,r=2,z=50.
  let mut painter = Painter::new(TermCaps::full().without(Feature::Sync));
  let mut out = Vec::new();
  painter.paint(&mut out, &Arc::new(s.frame()));
  let text = String::from_utf8_lossy(&out);
  assert!(
    text.contains("a=a,r=2,z=50,q=2,i=1073741824\x1b\\"),
    "{text:?}"
  );

  // Delete only frame 2 with d=F,r=2: preserves frames 1 and 3 and replays
  // a=d,d=F,r=2 to the terminal.
  feed(&mut s, b"\x1b_Ga=d,d=F,I=7,r=2\x1b\\");
  assert_eq!(s.images().get_ref(id).unwrap().frames, 2);
  out.clear();
  painter.paint(&mut out, &Arc::new(s.frame()));
  let text = String::from_utf8_lossy(&out);
  assert!(
    text.contains("a=d,d=F,r=2,q=2,i=1073741824\x1b\\"),
    "{text:?}"
  );

  // Snapshot reconstructs frame count accurately across explicit r=2 and d=F,r=2.
  let json = serde_json::to_vec(&s.snapshot()).unwrap();
  let restored =
    Screen::from_snapshot(&serde_json::from_slice(&json).unwrap()).unwrap();
  assert_eq!(restored.images().get_ref(id).unwrap().frames, 2);
}

#[test]
fn zlib_compressed_png_and_raw_images_validate_correctly() {
  let mut s = screen(10, 4);
  // Zlib-compressed PNG: dimensions come from the decompressed IHDR.
  let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
  png.extend_from_slice(&13u32.to_be_bytes());
  png.extend_from_slice(b"IHDR");
  png.extend_from_slice(&20u32.to_be_bytes());
  png.extend_from_slice(&40u32.to_be_bytes());
  png.extend_from_slice(&[8, 6, 0, 0, 0]);
  let z_png = miniz_oxide::deflate::compress_to_vec_zlib(&png, 6);
  let replies = feed(
    &mut s,
    format!("\x1b_Ga=T,f=100,o=z,i=1;{}\x1b\\", b64(&z_png)).as_bytes(),
  );
  assert_eq!(replies, vec![b"\x1b_Gi=1;OK\x1b\\".to_vec()]);
  let img = s.images().get(1).unwrap();
  // Zlib-wrapped PNGs are stored decompressed so attached Kitty terminals
  // can display them without needing `S=`.
  assert!(!img.data.zlib);
  assert_eq!(img.data.bytes.as_ref(), png.as_slice());
  assert_eq!((img.data.width, img.data.height), (20, 40));
  assert_eq!(
    (s.frame().placements[0].cols, s.frame().placements[0].rows),
    (2, 2)
  );
  let mut painter = Painter::new(TermCaps::full().without(Feature::Sync));
  let mut out = Vec::new();
  painter.paint(&mut out, &Arc::new(s.frame()));
  let text = String::from_utf8_lossy(&out);
  assert!(text.contains("f=100,"), "{text:?}");
  assert!(
    !text.contains("o=z"),
    "decompressed PNG omits o=z: {text:?}"
  );

  // Zlib-compressed RGB: valid size succeeds, wrong size & corrupt stream fail.
  let z_rgb = miniz_oxide::deflate::compress_to_vec_zlib(&rgb_2x1(), 6);
  let replies = feed(
    &mut s,
    format!("\x1b_Ga=t,f=24,s=2,v=1,o=z,i=2;{}\x1b\\", b64(&z_rgb)).as_bytes(),
  );
  assert_eq!(replies, vec![b"\x1b_Gi=2;OK\x1b\\".to_vec()]);
  let replies = feed(
    &mut s,
    format!("\x1b_Ga=t,f=24,s=3,v=1,o=z,i=3;{}\x1b\\", b64(&z_rgb)).as_bytes(),
  );
  assert!(
    String::from_utf8_lossy(&replies[0]).contains("EINVAL:data size"),
    "{replies:?}"
  );
  let replies = feed(
    &mut s,
    format!("\x1b_Ga=t,f=24,s=2,v=1,o=z,i=4;{}\x1b\\", b64(b"not-zlib"))
      .as_bytes(),
  );
  assert!(
    String::from_utf8_lossy(&replies[0])
      .contains("EINVAL:failed to decompress"),
    "{replies:?}"
  );
}

#[test]
fn unicode_placeholder_diacritic_inheritance_high_byte_and_slot_compaction() {
  let mut s = screen(10, 4);
  let data = b64(&rgb_2x1());
  // Image ID with non-zero MSB: 0x02_010203 = 33620483.
  let id: u32 = (2 << 24) | (1 << 16) | (2 << 8) | 3;
  feed(
    &mut s,
    format!("\x1b_Ga=T,U=1,f=24,s=2,v=1,i={id},c=3,r=2,q=2;{data}\x1b\\")
      .as_bytes(),
  );
  let r0 = placeholder::mark(0).unwrap();
  let r1 = placeholder::mark(1).unwrap();
  let c0 = placeholder::mark(0).unwrap();
  let c1 = placeholder::mark(1).unwrap();
  let msb2 = placeholder::mark(2).unwrap();
  // Row 0: cell 0 has (r0, c0, msb=2), cell 1 has NO diacritics (inherits r0, c1, msb=2),
  // cell 2 has (r0, c2) with 2 diacritics (inherits msb=2!).
  // Row 1: cell 0 has only 1 diacritic (r1) after a row-0 cell -> resets col=0, msb=0 (not our high-byte image),
  // then explicit (r1, c0, msb2) + (r1 only, inherits c1 & msb2).
  let c2 = placeholder::mark(2).unwrap();
  let seq = format!(
    "\x1b[38;2;1;2;3m\
     \u{10EEEE}{r0}{c0}{msb2}\u{10EEEE}\u{10EEEE}{r0}{c2}\r\n\
     \u{10EEEE}{r1}{c0}{msb2}\u{10EEEE}{r1}\u{10EEEE}\x1b[m"
  );
  feed(&mut s, seq.as_bytes());
  let frame = s.frame();
  assert_eq!(frame.placements.len(), 1, "{:?}", frame.placements);
  assert_eq!(
    (
      frame.placements[0].row,
      frame.placements[0].col,
      frame.placements[0].cols,
      frame.placements[0].rows
    ),
    (0, 0, 3, 2)
  );
  let _ = c1;

  // Placeholder slot compaction: writing > 1024 distinct image ids keeps working.
  let mut s = screen(10, 2);
  for n in 1u32..=1100 {
    let r = (n >> 16) & 0xFF;
    let g = (n >> 8) & 0xFF;
    let b = n & 0xFF;
    feed(
      &mut s,
      format!("\x1b[1;1H\x1b[38;2;{r};{g};{b}m\u{10EEEE}{r0}{c0}").as_bytes(),
    );
  }
  feed(
    &mut s,
    format!("\x1b_Ga=T,U=1,f=24,s=2,v=1,i=1100,c=1,r=1,q=2;{data}\x1b\\")
      .as_bytes(),
  );
  assert_eq!(s.frame().placements.len(), 1);
}

#[test]
fn protocol_rules_mutual_exclusion_base64_anonymous_cursor_stay_and_numbers() {
  let mut s = screen(10, 3);
  let data = b64(&rgb_2x1());
  // Both i and I -> EINVAL.
  let replies = feed(
    &mut s,
    format!("\x1b_Ga=t,f=24,s=2,v=1,i=1,I=2;{data}\x1b\\").as_bytes(),
  );
  assert!(
    String::from_utf8_lossy(&replies[0]).contains("EINVAL"),
    "{replies:?}"
  );

  // Invalid base64 -> EINVAL.
  let replies = feed(&mut s, b"\x1b_Ga=t,f=24,s=2,v=1,i=1;!!!not-b64!!!\x1b\\");
  assert!(
    String::from_utf8_lossy(&replies[0]).contains("EINVAL:invalid base64"),
    "{replies:?}"
  );

  // Anonymous image (i=0, I=0): no OK reply.
  let replies = feed(
    &mut s,
    format!("\x1b_Ga=T,f=24,s=2,v=1;{data}\x1b\\").as_bytes(),
  );
  assert!(
    replies.is_empty(),
    "anonymous image must not reply OK: {replies:?}"
  );
  assert_eq!(s.frame().placements.len(), 1);

  // C=1 on bottom row does not scroll the screen or move the cursor.
  feed(&mut s, b"\x1b[3;1Hbottom");
  let base_before = s.grid().row_base();
  feed(
    &mut s,
    format!("\x1b[3;1H\x1b_Ga=T,f=24,s=2,v=1,i=5,r=2,C=1,q=2;{data}\x1b\\")
      .as_bytes(),
  );
  assert_eq!(s.grid().row_base(), base_before, "C=1 must not scroll");
  assert_eq!(s.cursor_position(), (2, 0));

  // Multiple images with the same number I: deleting newest reveals older.
  feed(
    &mut s,
    format!("\x1b_Ga=t,f=24,s=2,v=1,I=9,q=2;{data}\x1b\\").as_bytes(),
  );
  let first_id = s.images().get_by_number(9).unwrap().id;
  feed(
    &mut s,
    format!("\x1b_Ga=t,f=24,s=2,v=1,I=9,q=2;{data}\x1b\\").as_bytes(),
  );
  let second_id = s.images().get_by_number(9).unwrap().id;
  assert_ne!(first_id, second_id);
  feed(&mut s, b"\x1b_Ga=d,d=N,I=9\x1b\\");
  assert_eq!(s.images().get_by_number(9).unwrap().id, first_id);

  // d=R with huge range completes instantly and deletes matching images.
  feed(&mut s, b"\x1b_Ga=d,d=R,x=1,y=4294967295\x1b\\");
  assert!(s.images().is_empty());

  // Quiet mode and addressing are preserved for rejected control values.
  let replies = feed(
    &mut s,
    format!("\x1b_Ga=T,q=2,i=7,f=24,s=2,v=1,o=x;{data}\x1b\\").as_bytes(),
  );
  assert!(
    replies.is_empty(),
    "q=2 must suppress o=x error: {replies:?}"
  );
  let replies = feed(
    &mut s,
    format!("\x1b_Ga=T,i=7,f=24,s=2,v=1,o=x;{data}\x1b\\").as_bytes(),
  );
  assert_eq!(
    replies,
    vec![b"\x1b_Gi=7;EINVAL:unknown compression\x1b\\".to_vec()]
  );
}

#[test]
fn quota_eviction_removes_parent_and_relative_children() {
  use crate::term::image::store::{
    AnimationCommand, AnimationFrame, ImageData,
  };
  let mut s = screen(10, 4);
  let data = b64(&rgb_2x1());
  // Parent image needs enough bytes (> 1 MiB) so image 2's growth pushes
  // total store bytes past MAX_STORE_BYTES before image 2 hits the per-image
  // quota on its own.
  let parent_data = ImageData {
    format: Format::Rgba,
    zlib: false,
    width: 1024,
    height: 512,
    bytes: vec![0u8; 2 * 1024 * 1024].into(),
  };
  let parent = s.images.insert(1, 0, parent_data);
  let place_parent =
    crate::term::image::kitty::Command::parse(b"a=p,i=1,p=1,c=1,r=1,q=2")
      .unwrap();
  s.place_image(&parent, &place_parent, false).unwrap();
  feed(
    &mut s,
    format!("\x1b_Ga=T,f=24,s=2,v=1,i=2,p=2,P=1,Q=1,H=1,q=2;{data}\x1b\\")
      .as_bytes(),
  );
  feed(
    &mut s,
    format!("\x1b[3;1H\x1b_Ga=T,f=24,s=2,v=1,i=3,p=3,q=2;{data}\x1b\\")
      .as_bytes(),
  );
  assert_eq!(s.frame().placements.len(), 3);

  // Grow image 3's animation history past the store quota so image 1 is
  // evicted (sharing one 1 MiB buffer across frames to stay fast).
  let frame = AnimationCommand::Frame(AnimationFrame {
    data: ImageData {
      format: Format::Rgba,
      zlib: false,
      width: 512,
      height: 512,
      bytes: vec![0u8; 1024 * 1024].into(),
    },
    control: String::new(),
  });
  while s.images.get_ref(1).is_some() {
    s.images.append(3, frame.clone()).unwrap();
  }
  // A subsequent protocol command triggers eviction pruning.
  feed(&mut s, b"\x1b_Ga=a,i=3,s=1,q=2\x1b\\");
  assert!(s.images().get(1).is_none());
  assert!(
    s.images().get(2).is_some(),
    "a child image with an id keeps its data when its parent is evicted"
  );
  assert!(s.images().get(3).is_some());
  assert_eq!(s.frame().placements.len(), 1);
  assert_eq!(s.frame().placements[0].key, s.images().key_of(3).unwrap());
}

#[test]
fn omitted_q_and_anonymous_same_image_relative_placements() {
  let mut s = screen(20, 8);
  let data = b64(&rgb_2x1());
  // Parent created with a nonzero placement id p=13; child omits Q.
  feed(
    &mut s,
    format!("\x1b[3;4H\x1b_Ga=T,f=24,s=2,v=1,i=2,p=13,q=2;{data}\x1b\\")
      .as_bytes(),
  );
  feed(
    &mut s,
    format!("\x1b_Ga=t,f=24,s=2,v=1,i=3,q=2;{data}\x1b\\").as_bytes(),
  );
  let replies = feed(&mut s, b"\x1b_Ga=p,i=3,p=1,P=2,H=1,V=1\x1b\\");
  assert_eq!(replies, vec![b"\x1b_Gi=3,p=1;OK\x1b\\".to_vec()]);
  let child = s
    .frame()
    .placements
    .iter()
    .find(|p| p.key == s.images().key_of(3).unwrap())
    .cloned()
    .unwrap();
  assert_eq!((child.row, child.col), (3, 4));
  // Survives snapshot with resolved parent placement id.
  let json = serde_json::to_vec(&s.snapshot()).unwrap();
  let restored =
    Screen::from_snapshot(&serde_json::from_slice(&json).unwrap()).unwrap();
  let rchild = restored
    .frame()
    .placements
    .iter()
    .find(|p| p.key == restored.images().key_of(3).unwrap())
    .cloned()
    .unwrap();
  assert_eq!((rchild.row, rchild.col), (3, 4));

  // Anonymous relative child (p=0) referencing an anonymous parent (p=0)
  // of the SAME image does not self-retain when the parent is deleted.
  let mut s = screen(20, 8);
  feed(
    &mut s,
    format!("\x1b[3;3H\x1b_Ga=T,f=24,s=2,v=1,i=1,q=2;{data}\x1b\\").as_bytes(),
  );
  let replies = feed(&mut s, b"\x1b_Ga=p,i=1,P=1,H=3,V=0\x1b\\");
  assert_eq!(replies, vec![b"\x1b_Gi=1;OK\x1b\\".to_vec()]);
  assert_eq!(s.frame().placements.len(), 2);
  // Delete only the parent at cell (3, 3) (1-based).
  feed(&mut s, b"\x1b_Ga=d,d=p,x=3,y=3\x1b\\");
  assert!(
    s.frame().placements.is_empty(),
    "deleting anonymous parent must prune its anonymous child on the same image"
  );
}

#[test]
fn last_frame_delete_and_oversized_frame_rejection() {
  let mut s = screen(10, 4);
  // 1x1 root image.
  feed(&mut s, b"\x1b_Ga=T,f=24,s=1,v=1,i=1,p=1,q=2;AAAA\x1b\\");
  // Frame larger than target image (2x1 on 1x1) or out-of-bounds offset -> EINVAL.
  let replies = feed(
    &mut s,
    format!("\x1b_Ga=f,f=24,s=2,v=1,i=1;{}\x1b\\", b64(&rgb_2x1())).as_bytes(),
  );
  assert!(
    String::from_utf8_lossy(&replies[0]).contains("EINVAL"),
    "{replies:?}"
  );
  let replies = feed(&mut s, b"\x1b_Ga=f,f=24,s=1,v=1,x=1,i=1;AAAA\x1b\\");
  assert!(
    String::from_utf8_lossy(&replies[0]).contains("EINVAL"),
    "{replies:?}"
  );
  assert_eq!(s.images().get_ref(1).unwrap().frames, 1);

  // d=f on sole frame preserves the image and its frame count.
  feed(&mut s, b"\x1b_Ga=d,d=f,i=1,r=1\x1b\\");
  assert_eq!(s.images().get_ref(1).unwrap().frames, 1);
  assert_eq!(s.frame().placements.len(), 1);

  // Paint it so the painter tracks it, then delete the sole frame with d=F:
  // image and placements are removed, and painter deletes the image on client.
  let mut painter = Painter::new(TermCaps::full().without(Feature::Sync));
  let mut out = Vec::new();
  painter.paint(&mut out, &Arc::new(s.frame()));
  feed(&mut s, b"\x1b_Ga=d,d=F,i=1,r=1\x1b\\");
  assert!(s.images().get(1).is_none());
  assert!(s.frame().placements.is_empty());
  out.clear();
  painter.paint(&mut out, &Arc::new(s.frame()));
  assert!(
    String::from_utf8_lossy(&out).contains("a=d,d=I,q=2,i=1073741824"),
    "{:?}",
    String::from_utf8_lossy(&out)
  );
}

#[test]
fn image_number_order_survives_snapshot_and_id_reuse() {
  let mut s = screen(10, 4);
  let data = b64(&rgb_2x1());
  feed(
    &mut s,
    format!("\x1b_Ga=t,f=24,s=2,v=1,I=5,q=2;{data}\x1b\\").as_bytes(),
  );
  let id_a = s.images().get_by_number(5).unwrap().id;
  feed(
    &mut s,
    format!("\x1b_Ga=t,f=24,s=2,v=1,I=5,q=2;{data}\x1b\\").as_bytes(),
  );
  let id_b = s.images().get_by_number(5).unwrap().id;
  assert!(id_b > id_a);
  // Free the older, lower-id image, then snapshot and restore (allocator resets).
  feed(&mut s, format!("\x1b_Ga=d,d=I,i={id_a}\x1b\\").as_bytes());
  let snap1 = serde_json::to_vec(&s.snapshot()).unwrap();
  let mut s =
    Screen::from_snapshot(&serde_json::from_slice(&snap1).unwrap()).unwrap();
  // Transmit a newer image with I=5: it reuses the lower id (`id_a < id_b`).
  feed(
    &mut s,
    format!("\x1b_Ga=t,f=24,s=2,v=1,I=5,q=2;{data}\x1b\\").as_bytes(),
  );
  let id_c = s.images().get_by_number(5).unwrap().id;
  assert!(id_c < id_b);
  // Snapshot and restore a second time: id_c must STILL be the newest for I=5.
  let snap2 = serde_json::to_vec(&s.snapshot()).unwrap();
  let s =
    Screen::from_snapshot(&serde_json::from_slice(&snap2).unwrap()).unwrap();
  assert_eq!(s.images().get_by_number(5).unwrap().id, id_c);
}

#[test]
fn shared_memory_truncation_releases_excess_capacity() {
  let cmd =
    crate::term::image::kitty::Command::parse(b"a=t,t=s,f=24,s=1,v=1").unwrap();
  let mut big = vec![0u8; 64 * 1024];
  assert!(big.capacity() >= 64 * 1024);
  let (w, h, zlib) =
    super::graphics::validate_image_data(Format::Rgb, &cmd, &mut big).unwrap();
  assert_eq!((w, h, zlib), (1, 1, false));
  assert_eq!(big.len(), 3);
  assert!(
    big.capacity() < 1024,
    "excess capacity must be released: {}",
    big.capacity()
  );
}

#[test]
fn snapshot_preserves_anonymous_relative_parent_identity() {
  let mut s = screen(20, 6);
  let data = b64(&rgb_2x1());
  // Root placement of i=1 at (0, 0).
  feed(
    &mut s,
    format!("\x1b[1;1H\x1b_Ga=T,f=24,s=2,v=1,i=1,q=2;{data}\x1b\\").as_bytes(),
  );
  // Anonymous relative placement of i=2 anchored to i=1 at (0, 2).
  feed(
    &mut s,
    format!("\x1b_Ga=T,f=24,s=2,v=1,i=2,P=1,H=2,V=0,q=2;{data}\x1b\\")
      .as_bytes(),
  );
  // Child i=3 anchored to that anonymous relative placement of i=2 -> (0, 4).
  feed(
    &mut s,
    format!("\x1b_Ga=T,f=24,s=2,v=1,i=3,P=2,H=2,V=0,q=2;{data}\x1b\\")
      .as_bytes(),
  );
  // Now add an anonymous classic placement of i=2 at (2, 0).
  feed(&mut s, b"\x1b[3;1H\x1b_Ga=p,i=2,q=2\x1b\\");

  let find_i3 = |sc: &Screen| {
    let key = sc.images().key_of(3).unwrap();
    sc.frame()
      .placements
      .iter()
      .find(|p| p.key == key)
      .map(|p| (p.row, p.col))
      .unwrap()
  };
  assert_eq!(find_i3(&s), (0, 4));
  let json = serde_json::to_vec(&s.snapshot()).unwrap();
  let restored =
    Screen::from_snapshot(&serde_json::from_slice(&json).unwrap()).unwrap();
  assert_eq!(
    find_i3(&restored),
    (0, 4),
    "snapshot must restore the exact anonymous relative parent, not the later classic placement"
  );
}

#[test]
fn moving_parent_with_scroll_preserves_relative_children() {
  // 5-row screen with zero scrollback so scrolling drops row 0 immediately.
  let mut s = Screen::new(
    Size {
      width: 20,
      height: 5,
    },
    0,
  );
  s.set_cell_pixels(10, 20);
  let data = b64(&rgb_2x1());
  // Parent (i=1, p=1) on row 0, col 0; child (i=2, p=2) at H=2, V=0.
  feed(
    &mut s,
    format!("\x1b[1;1H\x1b_Ga=T,f=24,s=2,v=1,i=1,p=1,q=2;{data}\x1b\\")
      .as_bytes(),
  );
  feed(
    &mut s,
    format!("\x1b_Ga=T,f=24,s=2,v=1,i=2,p=2,P=1,Q=1,H=2,V=0,q=2;{data}\x1b\\")
      .as_bytes(),
  );
  assert_eq!(s.frame().placements.len(), 2);

  // Move parent (i=1, p=1) to the last row with r=2 (forces a 1-row scroll).
  feed(&mut s, b"\x1b[5;1H\x1b_Ga=p,i=1,p=1,r=2,q=2\x1b\\");
  let frame = s.frame();
  assert_eq!(
    frame.placements.len(),
    2,
    "child must survive parent scroll"
  );
  let parent = frame
    .placements
    .iter()
    .find(|p| p.key == s.images().key_of(1).unwrap())
    .unwrap();
  let child = frame
    .placements
    .iter()
    .find(|p| p.key == s.images().key_of(2).unwrap())
    .unwrap();
  assert_eq!((parent.row, parent.col), (3, 0));
  assert_eq!((child.row, child.col), (3, 2));
}

#[test]
fn replacing_or_removing_parent_orphans_child_images() {
  let mut s = screen(10, 4);
  let data = b64(&rgb_2x1());
  // Parent i=1 with relative child i=2.
  feed(
    &mut s,
    format!("\x1b[1;1H\x1b_Ga=T,f=24,s=2,v=1,i=1,p=1,q=2;{data}\x1b\\")
      .as_bytes(),
  );
  feed(
    &mut s,
    format!("\x1b_Ga=T,f=24,s=2,v=1,i=2,p=2,P=1,Q=1,H=1,q=2;{data}\x1b\\")
      .as_bytes(),
  );
  // Retransmitting i=1 replaces the old parent; child i=2 loses its
  // placement but keeps its data.
  feed(
    &mut s,
    format!("\x1b_Ga=T,f=24,s=2,v=1,i=1,p=1,q=2;{data}\x1b\\").as_bytes(),
  );
  assert!(s.images().get(1).is_some());
  assert_eq!(s.frame().placements.len(), 1);
  assert!(
    s.images().get(2).is_some(),
    "a child image with an id keeps its data"
  );

  // Sole-frame d=F on the parent frees it and its orphaned child image.
  feed(
    &mut s,
    format!("\x1b_Ga=T,f=24,s=2,v=1,i=3,p=3,P=1,Q=1,H=1,q=2;{data}\x1b\\")
      .as_bytes(),
  );
  feed(&mut s, b"\x1b_Ga=d,d=F,i=1,r=1\x1b\\");
  assert!(s.images().get(1).is_none());
  assert!(s.images().get(3).is_none());
  assert!(s.frame().placements.is_empty());
}

#[test]
fn rejected_chunked_transmissions_drain_and_honor_continuation_quiet() {
  let mut s = screen(10, 4);
  // Invalid base64 first chunk with q=2,m=1 followed by m=0 -> no replies at all.
  let r1 = feed(&mut s, b"\x1b_Ga=t,q=2,f=24,s=1,v=1,i=1,m=1;!!!\x1b\\");
  let r2 = feed(&mut s, b"\x1b_Gm=0;AAAA\x1b\\");
  assert!(r1.is_empty() && r2.is_empty(), "r1={r1:?} r2={r2:?}");

  // Rejected o=x with m=1 followed by m=0 -> only the single o=x error.
  let r1 = feed(&mut s, b"\x1b_Ga=t,f=24,s=1,v=1,i=7,o=x,m=1;AAAA\x1b\\");
  let r2 = feed(&mut s, b"\x1b_Gm=0;AAAA\x1b\\");
  assert_eq!(
    r1,
    vec![b"\x1b_Gi=7;EINVAL:unknown compression\x1b\\".to_vec()]
  );
  assert!(r2.is_empty(), "drained final chunk must not reply: {r2:?}");

  // Malformed continuation chunk with q=2 suppresses error reply.
  let r1 = feed(&mut s, b"\x1b_Ga=t,f=24,s=1,v=1,i=8,m=1;AA\x1b\\");
  let r2 = feed(&mut s, b"\x1b_Gq=2,m=x;AA\x1b\\");
  assert!(r1.is_empty() && r2.is_empty(), "r1={r1:?} r2={r2:?}");
}

#[test]
fn virtual_parent_anchors_child_to_visible_placeholder_coords() {
  let mut s = screen(10, 4);
  let data = b64(&rgb_2x1());
  // Virtual parent 2x2; child at H=3, V=0.
  feed(
    &mut s,
    format!("\x1b_Ga=T,U=1,f=24,s=2,v=1,i=1,p=1,c=2,r=2,q=2;{data}\x1b\\")
      .as_bytes(),
  );
  feed(
    &mut s,
    format!(
      "\x1b_Ga=T,f=24,s=2,v=1,i=2,p=2,P=1,Q=1,H=3,V=0,c=1,r=1,q=2;{data}\x1b\\"
    )
    .as_bytes(),
  );
  // Only the second row of the virtual image (img_row=1) is visible at screen (0, 0).
  let r1 = placeholder::mark(1).unwrap();
  let c0 = placeholder::mark(0).unwrap();
  feed(
    &mut s,
    format!("\x1b[1;1H\x1b[38;5;1;58:5:1m\u{10EEEE}{r1}{c0}\x1b[m").as_bytes(),
  );
  let child_key = s.images().key_of(2).unwrap();
  let child = s
    .frame()
    .placements
    .iter()
    .find(|p| p.key == child_key)
    .cloned()
    .unwrap();
  assert_eq!((child.row, child.col), (0, 3));
  // Positional delete at (row=0, col=3) (1-based: x=4, y=1) removes the child.
  feed(&mut s, b"\x1b_Ga=d,d=p,x=4,y=1\x1b\\");
  assert!(!s.frame().placements.iter().any(|p| p.key == child_key));
}

#[test]
fn frame_delete_reports_enospc_when_at_store_quota() {
  use crate::term::image::store::{
    AnimationCommand, AnimationFrame, ImageData, MAX_STORE_BYTES,
  };
  let mut s = screen(10, 4);
  feed(&mut s, b"\x1b_Ga=t,f=24,s=1,v=1,i=1,q=2;AAAA\x1b\\");
  let data = ImageData {
    format: Format::Rgba,
    zlib: false,
    width: 512,
    height: 512,
    bytes: vec![0u8; 1024 * 1024].into(),
  };
  let frame = AnimationFrame {
    data: data.clone(),
    control: String::new(),
  };
  while s.images.bytes() + std::mem::size_of::<AnimationCommand>() + 1024 * 1024
    <= MAX_STORE_BYTES
  {
    s.images.append_frame(1, frame.clone(), 0).unwrap();
  }
  let remaining = MAX_STORE_BYTES - s.images.bytes();
  let mut last = data;
  last.bytes = last
    .bytes
    .slice(..remaining - std::mem::size_of::<AnimationCommand>());
  s.images
    .append_frame(
      1,
      AnimationFrame {
        data: last,
        control: String::new(),
      },
      0,
    )
    .unwrap();
  assert_eq!(s.images.bytes(), MAX_STORE_BYTES);

  // d=f cannot append another replay control -> reports ENOSPC (honoring q).
  let replies = feed(&mut s, b"\x1b_Ga=d,d=f,i=1,r=2\x1b\\");
  assert!(
    replies
      .first()
      .is_some_and(|r| String::from_utf8_lossy(r).contains("ENOSPC")),
    "{replies:?}"
  );
  let replies = feed(&mut s, b"\x1b_Ga=d,d=f,i=1,r=2,q=2\x1b\\");
  assert!(replies.is_empty());
}

#[test]
fn orphaned_relative_child_images_kept_on_delete_scroll_and_reflow() {
  let data = b64(&rgb_2x1());

  // 1. Lowercase d=i keeps the data of the parent and of its children,
  //    including when the parent is another placement of the same image.
  let mut s = screen(10, 5);
  feed(
    &mut s,
    format!(
      "\x1b[1;1H\x1b_Ga=T,f=24,s=2,v=1,i=1,p=1,q=2;{data}\x1b\\\
       \x1b_Ga=T,f=24,s=2,v=1,i=2,p=2,P=1,Q=1,H=1,q=2;{data}\x1b\\\
       \x1b_Ga=T,f=24,s=2,v=1,i=3,p=3,P=1,Q=1,H=2,q=2;{data}\x1b\\\
       \x1b[3;1H\x1b_Ga=p,i=3,p=4,q=2\x1b\\\
       \x1b_Ga=p,i=1,p=5,P=1,Q=1,H=4,q=2\x1b\\"
    )
    .as_bytes(),
  );
  // Lowercase d=i on i=1 followed immediately in the same chunk by a=p,i=2
  // and a=p,i=1.
  let replies = feed(
    &mut s,
    b"\x1b_Ga=d,d=i,i=1,p=1,q=2\x1b\\\
      \x1b_Ga=p,i=2\x1b\\\
      \x1b_Ga=p,i=1\x1b\\",
  );
  assert!(s.images().get(1).is_some(), "parent kept on lowercase d=i");
  assert!(s.images().get(2).is_some(), "orphaned child kept");
  assert!(
    s.images().get(3).is_some(),
    "child with another placement kept"
  );
  assert_eq!(
    replies,
    vec![
      b"\x1b_Gi=2;OK\x1b\\".to_vec(),
      b"\x1b_Gi=1;OK\x1b\\".to_vec(),
    ]
  );

  // 2. Scrolling a parent off a 0-scrollback screen keeps its child's data.
  let mut s = Screen::new(
    Size {
      width: 10,
      height: 3,
    },
    0,
  );
  feed(
    &mut s,
    format!(
      "\x1b[1;1H\x1b_Ga=T,f=24,s=2,v=1,i=1,p=1,c=1,r=1,q=2;{data}\x1b\\\
       \x1b_Ga=T,f=24,s=2,v=1,i=2,p=2,P=1,Q=1,H=1,V=1,c=1,r=1,q=2;{data}\x1b\\"
    )
    .as_bytes(),
  );
  feed(&mut s, b"\x1b[3;1H\n");
  assert!(s.images().get(1).is_some(), "classic parent stays in store");
  assert!(s.frame().placements.is_empty());
  assert!(
    s.images().get(2).is_some(),
    "child orphaned by scroll is kept"
  );

  // 3. Reflow dropping a parent keeps its child's data.
  let mut s = Screen::new(
    Size {
      width: 10,
      height: 5,
    },
    0,
  );
  feed(
    &mut s,
    format!(
      "\x1b[1;1H\x1b_Ga=T,f=24,s=2,v=1,i=1,p=1,c=1,r=1,q=2;{data}\x1b\\\
       \x1b_Ga=T,f=24,s=2,v=1,i=2,p=2,P=1,Q=1,H=1,V=1,c=1,r=1,q=2;{data}\x1b\\\
       \x1b[5;1Hbottom"
    )
    .as_bytes(),
  );
  s.set_size(2, 10);
  assert!(
    s.images().get(2).is_some(),
    "child orphaned by reflow is kept"
  );

  // 4. An anonymous child goes with its parent's placement, even on a
  //    lowercase delete: nothing could place it again.
  let mut s = screen(10, 4);
  feed(
    &mut s,
    format!(
      "\x1b_Ga=T,f=24,s=2,v=1,i=1,p=1,q=2;{data}\x1b\\\
       \x1b_Ga=T,f=24,s=2,v=1,P=1,Q=1,H=2;{data}\x1b\\"
    )
    .as_bytes(),
  );
  assert_eq!(s.images().len(), 2);
  feed(&mut s, b"\x1b_Ga=d,d=i,i=1,q=2\x1b\\");
  assert_eq!(s.images().len(), 1);
  assert!(s.images().get(1).is_some());
}

#[test]
fn delete_aborts_rejected_and_active_chunked_uploads() {
  let mut s = screen(10, 4);
  let data = b64(&rgb_2x1());
  feed(
    &mut s,
    format!("\x1b[1;1H\x1b_Ga=T,f=24,s=2,v=1,i=1,q=2;{data}\x1b\\").as_bytes(),
  );
  assert!(s.images().get(1).is_some());

  // Invalid initial chunk with m=1 installs a discarded pending transmission;
  // a=d must abort it and execute normally.
  let r1 = feed(&mut s, b"\x1b_Ga=t,s=bad,m=1,i=9;AAAA\x1b\\");
  assert_eq!(r1, vec![b"\x1b_Gi=9;EINVAL:bad number\x1b\\".to_vec()]);
  feed(&mut s, b"\x1b_Ga=d,d=A\x1b\\");
  assert!(
    s.images().get(1).is_none(),
    "a=d must execute instead of being drained"
  );

  // Active valid chunked upload is also aborted by a=d.
  feed(
    &mut s,
    format!("\x1b[1;1H\x1b_Ga=T,f=24,s=2,v=1,i=2,q=2;{data}\x1b\\").as_bytes(),
  );
  feed(&mut s, b"\x1b_Ga=t,f=24,s=2,v=1,i=3,m=1;AAAA\x1b\\");
  feed(&mut s, b"\x1b_Ga=d,d=I,i=2\x1b\\");
  assert!(s.images().get(2).is_none());
  assert!(s.images().get(3).is_none());
}

#[test]
fn moving_relative_parent_to_cursor_across_scroll_preserves_descendants() {
  let mut s = Screen::new(
    Size {
      width: 10,
      height: 5,
    },
    0,
  );
  let data = b64(&rgb_2x1());
  // Chain A (i=1, row 0) -> B (i=2, p=10, relative to A) -> C (i=3, relative to B).
  feed(
    &mut s,
    format!(
      "\x1b[1;1H\x1b_Ga=T,f=24,s=2,v=1,i=1,p=1,c=1,r=1,q=2;{data}\x1b\\\
       \x1b_Ga=T,f=24,s=2,v=1,i=2,p=10,P=1,Q=1,H=1,V=0,c=1,r=1,q=2;{data}\x1b\\\
       \x1b_Ga=T,f=24,s=2,v=1,i=3,p=20,P=2,Q=10,H=2,V=0,c=1,r=1,q=2;{data}\x1b\\"
    )
    .as_bytes(),
  );
  // Move B to a 2-row classic placement on the bottom row, scrolling A offscreen.
  feed(&mut s, b"\x1b[5;1H\x1b_Ga=p,i=2,p=10,c=1,r=2,q=2\x1b\\");
  let frame = s.frame();
  let key_a = s.images().key_of(1).unwrap();
  let key_b = s.images().key_of(2).unwrap();
  let key_c = s.images().key_of(3).expect("descendant C must survive");
  assert!(!frame.placements.iter().any(|p| p.key == key_a));
  let pb = frame.placements.iter().find(|p| p.key == key_b).unwrap();
  let pc = frame.placements.iter().find(|p| p.key == key_c).unwrap();
  assert_eq!((pb.row, pb.col), (3, 0));
  assert_eq!((pc.row, pc.col), (3, 2));
}

#[test]
fn virtual_parent_relative_child_survives_viewport_scrollback() {
  let mut s = Screen::new(
    Size {
      width: 10,
      height: 5,
    },
    20,
  );
  let data = b64(&rgb_2x1());
  // Push rows into history so scroll_screen_up(1) shifts the viewport.
  feed(&mut s, b"h0\r\nh1\r\nh2\r\nh3\r\nh4\r\nh5\r\n");

  let r0 = placeholder::mark(0).unwrap();
  let c0 = placeholder::mark(0).unwrap();

  // Case 1: virtual parent on bottom live row (row 4, col 2); child at V=-2, H=1.
  feed(
    &mut s,
    format!(
      "\x1b_Ga=T,U=1,f=24,s=2,v=1,i=1,p=1,c=1,r=1,q=2;{data}\x1b\\\
       \x1b_Ga=T,f=24,s=2,v=1,i=2,p=2,P=1,Q=1,H=1,V=-2,c=1,r=1,q=2;{data}\x1b\\\
       \x1b[5;3H\x1b[38;5;1;58:5:1m\u{10EEEE}{r0}{c0}\x1b[m"
    )
    .as_bytes(),
  );
  // Case 2: two instances of virtual parent i=3 at (row 2, col 5) and
  // (row 4, col 1) -> live min origin (2, 1); child i=4 at H=0, V=0.
  feed(
    &mut s,
    format!(
      "\x1b_Ga=T,U=1,f=24,s=2,v=1,i=3,p=1,c=1,r=1,q=2;{data}\x1b\\\
       \x1b_Ga=T,f=24,s=2,v=1,i=4,p=2,P=3,Q=1,H=0,V=0,c=1,r=1,q=2;{data}\x1b\\\
       \x1b[3;6H\x1b[38;5;3;58:5:1m\u{10EEEE}{r0}{c0}\x1b[m\
       \x1b[5;2H\x1b[38;5;3;58:5:1m\u{10EEEE}{r0}{c0}\x1b[m"
    )
    .as_bytes(),
  );

  let k2 = s.images().key_of(2).unwrap();
  let k4 = s.images().key_of(4).unwrap();
  let f0 = s.frame();
  let c2 = f0.placements.iter().find(|p| p.key == k2).unwrap();
  let c4 = f0.placements.iter().find(|p| p.key == k4).unwrap();
  assert_eq!((c2.row, c2.col), (2, 3));
  assert_eq!((c4.row, c4.col), (2, 1));

  // Scroll back 1 row: bottom live row leaves the viewport, but both
  // relative children stay visible and anchored to their live origins.
  s.scroll_screen_up(1);
  let f1 = s.frame();
  let c2 =
    f1.placements.iter().find(|p| p.key == k2).expect(
      "child 2 must stay visible when virtual parent scrolls below view",
    );
  let c4 = f1
    .placements
    .iter()
    .find(|p| p.key == k4)
    .expect("child 4 must stay visible");
  assert_eq!((c2.row, c2.col), (3, 3));
  assert_eq!((c4.row, c4.col), (3, 1));
}

#[test]
fn decompressed_png_releases_excess_capacity() {
  let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
  png.extend_from_slice(&13u32.to_be_bytes());
  png.extend_from_slice(b"IHDR");
  png.extend_from_slice(&16u32.to_be_bytes());
  png.extend_from_slice(&16u32.to_be_bytes());
  png.extend_from_slice(&[8, 6, 0, 0, 0]);
  // Add payload bytes so miniz_oxide grows and over-allocates its output Vec.
  png.extend(std::iter::repeat_n(0x42u8, 4096));
  let mut data = miniz_oxide::deflate::compress_to_vec_zlib(&png, 6);
  let cmd =
    crate::term::image::kitty::Command::parse(b"a=t,f=100,o=z,i=1").unwrap();
  let (w, h, zlib) =
    super::graphics::validate_image_data(Format::Png, &cmd, &mut data).unwrap();
  assert_eq!((w, h, zlib), (16, 16, false));
  assert_eq!(data.len(), png.len());
  assert_eq!(data.capacity(), data.len());
}

#[test]
fn anonymous_query_replies_ok_and_honors_quiet() {
  let mut s = screen(10, 4);
  let replies = feed(&mut s, b"\x1b_Ga=q,f=24,s=1,v=1;AAAA\x1b\\");
  assert_eq!(replies, vec![b"\x1b_G;OK\x1b\\".to_vec()]);

  // Quiet mode still suppresses OK on anonymous queries.
  let replies = feed(&mut s, b"\x1b_Ga=q,q=1,f=24,s=1,v=1;AAAA\x1b\\");
  assert!(replies.is_empty(), "{replies:?}");

  // Anonymous transmission without a=q still emits no OK reply.
  let replies = feed(&mut s, b"\x1b_Ga=t,f=24,s=1,v=1;AAAA\x1b\\");
  assert!(replies.is_empty(), "{replies:?}");
}

#[test]
fn discarded_chunked_upload_releases_buffer_capacity() {
  let mut s = screen(10, 4);
  let chunk = b64(&vec![0x55u8; 4096]);
  feed(
    &mut s,
    format!("\x1b_Ga=t,f=24,s=1,v=1,i=1,m=1;{chunk}\x1b\\").as_bytes(),
  );
  assert!(s.pending_image.as_ref().unwrap().data.capacity() >= 4096);

  // Failing continuation with m=1 enters discarded mode and drops the buffer.
  let replies = feed(&mut s, b"\x1b_Gm=1;!!!\x1b\\");
  assert_eq!(
    replies,
    vec![b"\x1b_Gi=1;EINVAL:invalid base64 payload\x1b\\".to_vec()]
  );
  let pending = s.pending_image.as_ref().unwrap();
  assert!(pending.discarded);
  assert_eq!(pending.data.capacity(), 0);
}

#[test]
fn overlapping_positional_delete_frees_relative_child_image_on_uppercase() {
  let mut s = screen(10, 4);
  let data = b64(&rgb_2x1());
  // Parent i=1 at (0, 0), overlapping child i=2 at H=0, V=0, and
  // non-overlapping child i=3 at H=3, V=0.
  feed(
    &mut s,
    format!(
      "\x1b[1;1H\x1b_Ga=T,f=24,s=2,v=1,i=1,p=1,c=1,r=1,q=2;{data}\x1b\\\
       \x1b_Ga=T,f=24,s=2,v=1,i=2,p=2,P=1,Q=1,H=0,V=0,c=1,r=1,q=2;{data}\x1b\\\
       \x1b_Ga=T,f=24,s=2,v=1,i=3,p=3,P=1,Q=1,H=3,V=0,c=1,r=1,q=2;{data}\x1b\\"
    )
    .as_bytes(),
  );
  // Deleting ONLY the non-overlapping child (x=4, y=1) keeps its image data
  // because its parent is still alive.
  feed(&mut s, b"\x1b_Ga=d,d=p,x=4,y=1\x1b\\");
  assert!(s.images().get(3).is_some());

  // Uppercase positional delete at (0, 0) hits both parent i=1 and
  // overlapping child i=2 and frees both; i=3, already unplaced by a
  // lowercase delete, keeps its data.
  feed(&mut s, b"\x1b_Ga=d,d=P,x=1,y=1\x1b\\");
  assert!(s.images().get(1).is_none());
  assert!(s.images().get(2).is_none());
  assert!(s.images().get(3).is_some());
}

#[test]
fn replayed_multichunk_animation_frame_preserves_frame_action() {
  let mut s = screen(10, 4);
  let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
  png.extend_from_slice(&13u32.to_be_bytes());
  png.extend_from_slice(b"IHDR");
  png.extend_from_slice(&16u32.to_be_bytes());
  png.extend_from_slice(&16u32.to_be_bytes());
  png.extend_from_slice(&[8, 6, 0, 0, 0]);
  // Large enough that decompressed base64 spans multiple 4096-byte chunks.
  png.extend(std::iter::repeat_n(0x42u8, 4096));
  let z_png = miniz_oxide::deflate::compress_to_vec_zlib(&png, 6);
  let z_b64 = b64(&z_png);

  // Transmit root image and a compressed PNG animation frame (small over wire,
  // multi-chunk after PNG decompression).
  feed(
    &mut s,
    format!("\x1b[1;1H\x1b_Ga=T,f=100,o=z,i=1,q=2;{z_b64}\x1b\\").as_bytes(),
  );
  let replies = feed(
    &mut s,
    format!("\x1b_Ga=f,f=100,o=z,i=1,z=40;{z_b64}\x1b\\").as_bytes(),
  );
  assert_eq!(replies, vec![b"\x1b_Gi=1,r=2;OK\x1b\\".to_vec()]);

  let mut painter = Painter::new(TermCaps::full().without(Feature::Sync));
  let mut out = Vec::new();
  painter.paint(&mut out, &Arc::new(s.frame()));
  let text = String::from_utf8_lossy(&out);
  assert!(
    text.contains("\x1b_Ga=f,q=2,m=0;"),
    "frame continuation chunks must carry a=f: {text:?}"
  );

  // Round-trip the painted output through another Screen.
  let mut downstream = screen(10, 4);
  downstream.process(&out);
  let replayed = downstream
    .frame()
    .images
    .values()
    .next()
    .cloned()
    .expect("replayed image");
  assert_eq!(replayed.frames, 2);
}

#[test]
fn delete_all_preserves_virtual_parents_and_does_not_cascade() {
  let mut s = screen(10, 4);
  let data = b64(&rgb_2x1());
  let r0 = placeholder::mark(0).unwrap();
  let c0 = placeholder::mark(0).unwrap();
  // Virtual parent i=1, classic placement i=2, and relative child i=3 of i=1.
  feed(
    &mut s,
    format!(
      "\x1b_Ga=T,U=1,f=24,s=2,v=1,i=1,p=1,c=1,r=1,q=2;{data}\x1b\\\
       \x1b[1;1H\x1b[38;5;1;58:5:1m\u{10EEEE}{r0}{c0}\x1b[m\
       \x1b[2;1H\x1b_Ga=T,f=24,s=2,v=1,i=2,p=2,c=1,r=1,q=2;{data}\x1b\\\
       \x1b_Ga=T,f=24,s=2,v=1,i=3,p=3,P=1,Q=1,H=2,V=0,c=1,r=1,q=2;{data}\x1b\\"
    )
    .as_bytes(),
  );

  // Lowercase d=a deletes visible placements (i=2, i=3) but preserves virtual
  // parent i=1; since i=1 survived, i=3 is not orphaned and stays in store.
  feed(&mut s, b"\x1b_Ga=d,d=a\x1b\\");
  let k1 = s.images().key_of(1).expect("virtual parent image kept");
  assert!(s.images().get(2).is_some());
  assert!(
    s.images().get(3).is_some(),
    "child image kept when virtual parent survives lowercase d=a"
  );
  assert!(
    s.frame().placements.iter().any(|p| p.key == k1),
    "virtual placeholder still renders"
  );

  // Re-attaching i=3 to i=1 succeeds; uppercase d=A frees i=3 while still
  // preserving virtual parent i=1.
  let replies = feed(&mut s, b"\x1b_Ga=p,i=3,p=3,P=1,Q=1,H=2,V=0\x1b\\");
  assert_eq!(replies, vec![b"\x1b_Gi=3,p=3;OK\x1b\\".to_vec()]);
  feed(&mut s, b"\x1b_Ga=d,d=A\x1b\\");
  assert!(s.images().get(1).is_some(), "virtual parent survives d=A");
  assert!(
    s.images().get(3).is_none(),
    "non-virtual child freed by d=A"
  );
}

#[cfg(unix)]
#[test]
fn short_file_read_rejected_before_gap_only_edit() {
  let mut s = screen(10, 4);
  feed(&mut s, b"\x1b_Ga=t,f=24,s=1,v=1,i=1,q=2;AAAA\x1b\\");
  let path = std::env::temp_dir().join(format!(
    "dekit-short-read-{}-{}.bin",
    std::process::id(),
    std::time::SystemTime::now()
      .duration_since(std::time::UNIX_EPOCH)
      .unwrap()
      .as_nanos()
  ));
  std::fs::write(&path, b"").unwrap();
  let encoded = b64(path.to_string_lossy().as_bytes());
  let replies = feed(
    &mut s,
    format!("\x1b_Ga=f,t=f,S=100,i=1,r=1,z=50;{encoded}\x1b\\").as_bytes(),
  );
  let _ = std::fs::remove_file(&path);
  assert_eq!(
    replies,
    vec![b"\x1b_Gi=1;EBADF:cannot read file\x1b\\".to_vec()]
  );
}

#[test]
fn store_append_frame_counts_and_snapshot_duplicate_r_precedence() {
  use crate::term::image::store::{
    AnimationCommand, AnimationFrame, FrameDeleteOutcome, ImageData,
  };
  let mut s = screen(10, 4);
  feed(&mut s, b"\x1b_Ga=t,f=24,s=1,v=1,i=1,q=2;AAAA\x1b\\");
  let frame = AnimationFrame {
    data: ImageData {
      format: Format::Rgb,
      zlib: false,
      width: 1,
      height: 1,
      bytes: vec![1, 2, 3].into(),
    },
    control: String::new(),
  };
  s.images.append(1, AnimationCommand::Frame(frame)).unwrap();
  assert_eq!(s.images().get(1).unwrap().frames, 2);
  let outcome = s
    .images
    .delete_frame(1, true, "a=d,d=F,r=1".into())
    .unwrap();
  assert_eq!(outcome, FrameDeleteOutcome::DeletedFrame);
  assert_eq!(s.images().get(1).unwrap().frames, 1);

  // Duplicate r=1,r=2: live parser uses last value (r=2 -> creates frame 2),
  // and snapshot restoration reconstructs the same frame count.
  let replies = feed(&mut s, b"\x1b_Ga=f,f=24,s=1,v=1,i=1,r=1,r=2;/wAA\x1b\\");
  assert_eq!(replies, vec![b"\x1b_Gi=1,r=2;OK\x1b\\".to_vec()]);
  assert_eq!(s.images().get(1).unwrap().frames, 2);
  let restored = Screen::from_snapshot(&s.snapshot()).unwrap();
  assert_eq!(restored.images().get(1).unwrap().frames, 2);
}

#[test]
fn delete_visible_preserves_unshown_virtual_relative_children() {
  let mut s = screen(10, 4);
  let data = b64(&rgb_2x1());
  // Virtual parent i=1 has no placeholders drawn yet; child i=2 is relative to it.
  feed(
    &mut s,
    format!(
      "\x1b_Ga=T,U=1,f=24,s=2,v=1,i=1,p=1,c=1,r=1,q=2;{data}\x1b\\\
       \x1b_Ga=T,f=24,s=2,v=1,i=2,p=2,P=1,Q=1,H=2,V=0,c=1,r=1,q=2;{data}\x1b\\"
    )
    .as_bytes(),
  );
  // Deleting all visible placements (d=A) must leave the invisible child intact.
  feed(&mut s, b"\x1b_Ga=d,d=A\x1b\\");
  assert!(s.images().get(1).is_some());
  assert!(s.images().get(2).is_some());

  // Drawing the parent's placeholder now makes the child appear at (0, 2).
  let r0 = placeholder::mark(0).unwrap();
  let c0 = placeholder::mark(0).unwrap();
  feed(
    &mut s,
    format!("\x1b[1;1H\x1b[38;5;1;58:5:1m\u{10EEEE}{r0}{c0}\x1b[m").as_bytes(),
  );
  let k2 = s.images().key_of(2).unwrap();
  let child = s
    .frame()
    .placements
    .iter()
    .find(|p| p.key == k2)
    .cloned()
    .expect("child should appear once parent placeholder is drawn");
  assert_eq!((child.row, child.col), (0, 2));
}

#[test]
fn pixel_offsets_clamped_to_cell_dimensions() {
  let mut s = screen(10, 4);
  s.set_cell_pixels(10, 20);
  feed(&mut s, b"\x1b[1;1Hkeep\x1b[4;1H");
  feed(
    &mut s,
    b"\x1b_Ga=T,f=24,s=1,v=1,i=1,X=4294967295,Y=4294967295,q=2;AAAA\x1b\\",
  );
  let frame = s.frame();
  assert_eq!(frame.placements.len(), 1);
  let p = &frame.placements[0];
  assert_eq!((p.cols, p.rows), (1, 1));
  assert_eq!((p.offset_x, p.offset_y), (9, 19));
  // Preceding content on row 0 was not scrolled away.
  assert_eq!(s.grid().row_base(), 0);
  let mut buf = [0u8; 4];
  assert_eq!(
    s.cell(0, 0)
      .unwrap()
      .text
      .as_str(&mut buf, &frame.tables.graphemes),
    "k"
  );
}

#[test]
fn relative_image_stays_aligned_when_wrapped_scrollback_exceeds_row_base() {
  let mut s = Screen::new(
    Size {
      width: 10,
      height: 4,
    },
    20,
  );
  // Push one 8-column line into history (row_base == 1).
  feed(&mut s, b"12345678\r\n\r\n\r\n\r\n");
  assert_eq!(s.grid().row_base(), 1);
  // Narrowing wraps that single history line into 2 view rows.
  s.set_size(4, 4);

  let data = b64(&rgb_2x1());
  let r0 = placeholder::mark(0).unwrap();
  let c0 = placeholder::mark(0).unwrap();
  feed(
    &mut s,
    format!(
      "\x1b_Ga=T,U=1,f=24,s=2,v=1,i=1,p=1,c=1,r=1,q=2;{data}\x1b\\\
       \x1b_Ga=T,f=24,s=2,v=1,i=2,p=2,P=1,Q=1,H=1,V=0,c=1,r=1,q=2;{data}\x1b\\\
       \x1b[1;1H\x1b[38;5;1;58:5:1m\u{10EEEE}{r0}{c0}\x1b[m"
    )
    .as_bytes(),
  );
  // Scroll back 2 rows so view_offset (2) exceeds row_base (1).
  s.scroll_screen_up(2);
  let frame = s.frame();
  let k1 = s.images().key_of(1).unwrap();
  let k2 = s.images().key_of(2).unwrap();
  let p1 = frame.placements.iter().find(|p| p.key == k1).unwrap();
  let p2 = frame.placements.iter().find(|p| p.key == k2).unwrap();
  assert_eq!(p1.row, 2);
  assert_eq!(
    (p2.row, p2.col),
    (2, 1),
    "relative child must stay aligned with virtual parent"
  );
}

#[test]
fn relative_placements_preserve_equal_z_stacking_order() {
  let mut s = screen(10, 4);
  // Distinct 1x1 RGB payloads so we can verify painter transmit order.
  feed(
    &mut s,
    b"\x1b[1;1H\x1b_Ga=T,f=24,s=1,v=1,i=1,p=1,c=1,r=1,q=2;AAAA\x1b\\\
      \x1b_Ga=T,f=24,s=1,v=1,i=2,p=2,P=1,Q=1,H=0,V=0,c=1,r=1,q=2;/wAA\x1b\\\
      \x1b[1;1H\x1b_Ga=T,f=24,s=1,v=1,i=3,p=3,c=1,r=1,q=2;AP8A\x1b\\",
  );
  let frame = s.frame();
  let k1 = s.images().key_of(1).unwrap();
  let k2 = s.images().key_of(2).unwrap();
  let k3 = s.images().key_of(3).unwrap();
  let order: Vec<_> = frame.placements.iter().map(|p| p.key).collect();
  assert_eq!(order, vec![k1, k2, k3]);

  let mut painter = Painter::new(TermCaps::full().without(Feature::Sync));
  let mut out = Vec::new();
  painter.paint(&mut out, &Arc::new(frame));
  let text = String::from_utf8_lossy(&out);
  let pos1 = text.find(";AAAA\x1b\\").expect("image 1 transmitted");
  let pos2 = text.find(";/wAA\x1b\\").expect("image 2 transmitted");
  let pos3 = text.find(";AP8A\x1b\\").expect("image 3 transmitted");
  assert!(
    pos1 < pos2 && pos2 < pos3,
    "client IDs must be assigned in 1, 2, 3 order: {text:?}"
  );
}

#[test]
fn out_of_range_frame_delete_clamps_to_last_frame_and_edit_ignores_base_frame()
{
  let mut s = screen(10, 4);
  // 1-frame root image.
  feed(&mut s, b"\x1b_Ga=t,f=24,s=1,v=1,i=1,q=2;AAAA\x1b\\");

  // Editing existing frame 1 with nonexistent base frame c=9 succeeds.
  let replies = feed(&mut s, b"\x1b_Ga=f,f=24,s=1,v=1,i=1,r=1,c=9;/wAA\x1b\\");
  assert_eq!(replies, vec![b"\x1b_Gi=1,r=1;OK\x1b\\".to_vec()]);
  assert_eq!(s.images().get(1).unwrap().frames, 1);

  // Creating a new frame with nonexistent base frame c=9 still returns ENOENT.
  let replies = feed(&mut s, b"\x1b_Ga=f,f=24,s=1,v=1,i=1,c=9;/wAA\x1b\\");
  assert_eq!(
    replies,
    vec![b"\x1b_Gi=1;ENOENT:no such frame\x1b\\".to_vec()]
  );

  // Add frames 2 and 3 (total 3 frames).
  feed(&mut s, b"\x1b_Ga=f,f=24,s=1,v=1,i=1,q=2;/wAA\x1b\\");
  feed(&mut s, b"\x1b_Ga=f,f=24,s=1,v=1,i=1,q=2;AP8A\x1b\\");
  assert_eq!(s.images().get(1).unwrap().frames, 3);

  // d=f,r=9 clamps to the last frame, leaving 2 frames (and survives snapshot).
  feed(&mut s, b"\x1b_Ga=d,d=f,i=1,r=9\x1b\\");
  assert_eq!(s.images().get(1).unwrap().frames, 2);
  let restored = Screen::from_snapshot(&s.snapshot()).unwrap();
  assert_eq!(restored.images().get(1).unwrap().frames, 2);

  // Delete down to 1 frame, then d=F,r=9 removes the sole remaining image.
  feed(&mut s, b"\x1b_Ga=d,d=f,i=1,r=9\x1b\\");
  assert_eq!(s.images().get(1).unwrap().frames, 1);
  feed(&mut s, b"\x1b_Ga=d,d=F,i=1,r=9\x1b\\");
  assert!(s.images().get(1).is_none());
}

/// An id the program picks in the range ids are allocated from still
/// names its image: a lowercase delete keeps the data.
#[test]
fn program_ids_in_the_allocated_range_are_not_anonymous() {
  let mut s = screen(10, 4);
  let data = b64(&rgb_2x1());
  feed(
    &mut s,
    format!("\x1b_Ga=T,f=24,s=2,v=1,i=3000000000,q=2;{data}\x1b\\").as_bytes(),
  );
  feed(&mut s, b"\x1b_Ga=d,d=i,i=3000000000\x1b\\");
  let replies = feed(&mut s, b"\x1b_Ga=p,i=3000000000\x1b\\");
  assert_eq!(replies, vec![b"\x1b_Gi=3000000000;OK\x1b\\".to_vec()]);
}

/// A program id that an anonymous image happens to hold moves the
/// anonymous image aside instead of replacing it.
#[test]
fn program_ids_do_not_replace_anonymous_images() {
  let mut s = screen(10, 4);
  let data = b64(&rgb_2x1());
  feed(
    &mut s,
    format!("\x1b_Ga=T,f=24,s=2,v=1;{data}\x1b\\").as_bytes(),
  );
  let anonymous = s.frame().placements[0].key;
  let taken = s.images().get_by_key(anonymous).unwrap().id;
  feed(
    &mut s,
    format!("\x1b_Ga=t,f=24,s=2,v=1,i={taken},q=2;{data}\x1b\\").as_bytes(),
  );
  let moved = s.images().get_by_key(anonymous).unwrap();
  assert_ne!(moved.id, taken);
  assert_eq!(s.images().get(moved.id).unwrap().key, anonymous);
  assert_ne!(s.images().key_of(taken), Some(anonymous));
  assert_eq!(s.frame().placements.len(), 1);
}

/// An anonymous image that is not shown is not kept: nothing could
/// name it again.
#[test]
fn unshown_anonymous_images_are_not_kept() {
  let mut s = screen(10, 4);
  let data = b64(&rgb_2x1());
  let replies = feed(
    &mut s,
    format!("\x1b_Ga=T,f=24,s=2,v=1,P=99;{data}\x1b\\").as_bytes(),
  );
  assert!(String::from_utf8_lossy(&replies[0]).contains("ENOPARENT"));
  feed(
    &mut s,
    format!("\x1b_Ga=t,f=24,s=2,v=1;{data}\x1b\\").as_bytes(),
  );
  assert!(s.images().is_empty());
}
