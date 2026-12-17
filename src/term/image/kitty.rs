//! The kitty graphics protocol: `ESC _ G <control> ; <payload> ESC \`.
//!
//! <https://sw.kovidgoyal.net/kitty/graphics-protocol/>

use base64::Engine as _;

#[cfg(unix)]
use super::store::MAX_IMAGE_BYTES;

/// One command's control data.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Command {
  /// `a`: t transmit, T transmit and display, p put, d delete, f frame,
  /// a animate, c compose, q query.
  pub action: u8,
  pub quiet: u8,
  pub format: u32,
  /// `t`: d direct, f file, t temporary file, s shared memory.
  pub medium: u8,
  pub width: u32,
  pub height: u32,
  pub size: u32,
  pub offset: u32,
  pub zlib: bool,
  pub more: bool,
  pub id: u32,
  pub number: u32,
  pub placement: u32,
  pub x: u32,
  pub y: u32,
  pub w: u32,
  pub h: u32,
  pub off_x: u32,
  pub off_y: u32,
  pub cols: u32,
  pub rows: u32,
  pub z: i32,
  pub has_z: bool,
  pub cursor_stay: bool,
  pub unicode: bool,
  pub parent_id: u32,
  pub parent_placement: u32,
  pub offset_cols: i32,
  pub offset_rows: i32,
  pub delete: u8,
  /// Keys of a frame, animation or compose command other than the
  /// data's, kept as text to replay.
  pub extra: String,
}

/// A control-data parse or validation error, carrying whatever quiet
/// level and addressing keys (`q`, `i`, `I`, `p`) were parsed alongside
/// it so replies still honor `q=2` and address the command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
  pub command: Box<Command>,
  pub message: &'static str,
}

impl Command {
  /// Parses the control data (the part before `;`).
  pub fn parse(control: &[u8]) -> Result<Command, ParseError> {
    let mut cmd = Command {
      action: b't',
      format: 32,
      medium: b'd',
      ..Command::default()
    };
    let mut extra = Vec::new();
    let mut first_error: Option<&'static str> = None;
    let mut record = |err: &'static str| {
      if first_error.is_none() {
        first_error = Some(err);
      }
    };
    for pair in control.split(|b| *b == b',') {
      if pair.is_empty() {
        continue;
      }
      let Some(eq) = pair.iter().position(|b| *b == b'=') else {
        record("EINVAL:malformed control data");
        continue;
      };
      let (key, value) = (&pair[..eq], &pair[eq + 1..]);
      if key.len() != 1 || value.is_empty() {
        record("EINVAL:malformed control data");
        continue;
      }
      let Ok(text) = std::str::from_utf8(value) else {
        record("EINVAL:bad value");
        continue;
      };
      let int = || text.parse::<i64>().map_err(|_| "EINVAL:bad number");
      let uint = || -> Result<u32, &'static str> {
        let n = int()?;
        if !(0..=u32::MAX as i64).contains(&n) {
          return Err("EINVAL:bad number");
        }
        Ok(n as u32)
      };
      let sint = || -> Result<i32, &'static str> {
        let n = int()?;
        Ok(n.clamp(i32::MIN as i64, i32::MAX as i64) as i32)
      };
      let res: Result<(), &'static str> = (|| {
        match key[0] {
          b'a' => {
            if value.len() != 1 {
              return Err("EINVAL:unknown action");
            }
            cmd.action = value[0];
          }
          b'q' => cmd.quiet = uint()?.min(2) as u8,
          b'f' => cmd.format = uint()?,
          b't' => {
            if value.len() != 1 {
              return Err("EINVAL:unknown transmission medium");
            }
            cmd.medium = value[0];
          }
          b's' => cmd.width = uint()?,
          b'v' => cmd.height = uint()?,
          b'S' => cmd.size = uint()?,
          b'O' => cmd.offset = uint()?,
          b'o' => {
            if value == b"z" {
              cmd.zlib = true;
            } else {
              return Err("EINVAL:unknown compression");
            }
          }
          b'm' => cmd.more = uint()? != 0,
          b'i' => cmd.id = uint()?,
          b'I' => cmd.number = uint()?,
          b'p' => cmd.placement = uint()?,
          b'x' => cmd.x = uint()?,
          b'y' => cmd.y = uint()?,
          b'w' => cmd.w = uint()?,
          b'h' => cmd.h = uint()?,
          b'X' => cmd.off_x = uint()?,
          b'Y' => cmd.off_y = uint()?,
          b'c' => cmd.cols = uint()?,
          b'r' => cmd.rows = uint()?,
          b'z' => {
            cmd.z = sint()?;
            cmd.has_z = true;
          }
          b'C' => cmd.cursor_stay = uint()? != 0,
          b'U' => cmd.unicode = uint()? != 0,
          b'P' => cmd.parent_id = uint()?,
          b'Q' => cmd.parent_placement = uint()?,
          b'H' => cmd.offset_cols = sint()?,
          b'V' => cmd.offset_rows = sint()?,
          b'd' => {
            if value.len() != 1 {
              return Err("EINVAL:unknown delete target");
            }
            cmd.delete = value[0];
          }
          _ => (),
        }
        Ok(())
      })();
      if let Err(err) = res {
        record(err);
      }
      // Frame, animation and compose commands reuse letters with other
      // meanings; keep them verbatim for replay.
      if !matches!(
        key[0],
        b'a' | b'q' | b'i' | b'I' | b'm' | b't' | b'S' | b'O'
      ) {
        extra.push(String::from_utf8_lossy(pair).into_owned());
      }
    }
    cmd.extra = extra.join(",");
    if let Some(message) = first_error {
      return Err(ParseError {
        command: Box::new(cmd),
        message,
      });
    }
    Ok(cmd)
  }

  /// Whether this placement is positioned relative to a parent placement.
  pub fn is_relative(&self) -> bool {
    self.parent_id != 0 || self.parent_placement != 0
  }
}

/// Result of parsing a continuation chunk's control data.
pub(crate) struct Continuation {
  pub more: bool,
  pub quiet: Option<u8>,
  pub error: Option<&'static str>,
}

/// Parses a continuation chunk's control data: only `m` (more), optional
/// `q` (quiet), and optional `a` (for chunked `a=f` frames) are meaningful.
/// Always scans every pair so `m` and `q` are preserved even on error.
pub(crate) fn parse_continuation(control: &[u8]) -> Continuation {
  let mut more = false;
  let mut quiet = None;
  let mut error = None;
  let mut record = |err: &'static str| {
    if error.is_none() {
      error = Some(err);
    }
  };
  for pair in control.split(|b| *b == b',') {
    if pair.is_empty() {
      continue;
    }
    let Some(eq) = pair.iter().position(|b| *b == b'=') else {
      record("EINVAL:malformed control data");
      continue;
    };
    let (key, value) = (&pair[..eq], &pair[eq + 1..]);
    if key.len() != 1 || value.is_empty() {
      record("EINVAL:malformed control data");
      continue;
    }
    let Ok(text) = std::str::from_utf8(value) else {
      record("EINVAL:bad value");
      continue;
    };
    match key[0] {
      b'm' => match text.parse::<u32>() {
        Ok(n) => more = n != 0,
        Err(_) => record("EINVAL:bad number"),
      },
      b'q' => match text.parse::<u32>() {
        Ok(n) => quiet = Some(n.min(2) as u8),
        Err(_) => record("EINVAL:bad number"),
      },
      _ => (),
    }
  }
  Continuation { more, quiet, error }
}

/// Whether `control` specifies a delete action (`a=d`), which aborts any
/// in-progress or discarded chunked transmission per the kitty protocol.
pub(crate) fn is_delete_command(control: &[u8]) -> bool {
  let mut action = b't';
  for pair in control.split(|b| *b == b',') {
    if let Some(value) = pair.strip_prefix(b"a=") {
      action = if value.len() == 1 { value[0] } else { 0 };
    }
  }
  action == b'd'
}

/// A transmission being received in chunks.
#[derive(Clone, Debug)]
pub struct Pending {
  pub command: Command,
  pub data: Vec<u8>,
  /// True after an earlier chunk failed and its error was already handled;
  /// remaining chunks are drained silently until `m=0`.
  pub discarded: bool,
}

/// Appends the decoded base64 `payload` to `out`; false (and `out` as it
/// was) when it is not base64.
pub(crate) fn decode_payload(payload: &[u8], out: &mut Vec<u8>) -> bool {
  if payload.is_empty() {
    return true;
  }
  let len = out.len();
  for engine in [
    &base64::engine::general_purpose::STANDARD,
    &base64::engine::general_purpose::STANDARD_NO_PAD,
  ] {
    if engine.decode_vec(payload, out).is_ok() {
      return true;
    }
    out.truncate(len);
  }
  false
}

/// Reads an image from a file, a temporary file or shared memory named
/// by the (decoded) payload, with kitty's restrictions.
#[cfg(unix)]
pub(crate) fn read_medium(
  command: &Command,
  name: &[u8],
) -> Result<Vec<u8>, &'static str> {
  use std::io::{Read, Seek, SeekFrom};
  let path = std::str::from_utf8(name).map_err(|_| "EBADF:cannot read file")?;
  if command.size as usize > MAX_IMAGE_BYTES {
    return Err("EFBIG:image too large");
  }
  // Read up to one byte past MAX_IMAGE_BYTES when `size` is omitted so
  // oversized files report EFBIG instead of truncating silently. For
  // uncompressed raw shared memory with `S` omitted, cap to the declared
  // pixel count so page-rounded or oversized shm objects never allocate
  // beyond what the image needs.
  let limit = if command.size > 0 {
    command.size as usize
  } else if command.medium == b's'
    && !command.zlib
    && command.width > 0
    && command.height > 0
    && let Some(bpp) = super::store::Format::from_code(command.format)
      .and_then(|f| f.bytes_per_pixel())
    && let Some(expected) = (command.width as usize)
      .checked_mul(command.height as usize)
      .and_then(|n| n.checked_mul(bpp))
    && expected <= MAX_IMAGE_BYTES
  {
    expected
  } else {
    MAX_IMAGE_BYTES + 1
  };
  match command.medium {
    b'f' | b't' => {
      use std::path::Path;
      let path = Path::new(path);
      if command.medium == b't' {
        // As kitty: named for the protocol, in a known temporary
        // directory, and not a symlink pointing elsewhere. All
        // rejections return the same error so callers cannot probe
        // local file existence or types.
        let name_ok = path.file_name().is_some_and(|n| {
          n.to_string_lossy().contains("tty-graphics-protocol")
        });
        let dir_ok = path.starts_with("/tmp")
          || path.starts_with("/dev/shm")
          || path.starts_with(std::env::temp_dir());
        if !name_ok || !dir_ok {
          log::debug!("kitty graphics: refusing temp path {path:?}");
          return Err("EBADF:cannot read file");
        }
        let meta = std::fs::symlink_metadata(path).map_err(|err| {
          log::debug!("kitty graphics: stat failed for {path:?}: {err}");
          "EBADF:cannot read file"
        })?;
        if !meta.file_type().is_file() {
          log::debug!("kitty graphics: non-regular temp path {path:?}");
          return Err("EBADF:cannot read file");
        }
      }
      let canonical = std::fs::canonicalize(path).map_err(|err| {
        log::debug!("kitty graphics: canonicalize failed for {path:?}: {err}");
        "EBADF:cannot read file"
      })?;
      if canonical.starts_with("/proc")
        || canonical.starts_with("/sys")
        || (canonical.starts_with("/dev") && !canonical.starts_with("/dev/shm"))
      {
        log::debug!("kitty graphics: refusing special path {canonical:?}");
        return Err("EBADF:cannot read file");
      }
      if command.medium == b't' {
        let in_temp = [
          Path::new("/tmp"),
          Path::new("/dev/shm"),
          std::env::temp_dir().as_path(),
        ]
        .into_iter()
        .filter_map(|dir| std::fs::canonicalize(dir).ok())
        .any(|dir| canonical.starts_with(dir));
        if !in_temp {
          log::debug!(
            "kitty graphics: canonical temp path outside temp dir {canonical:?}"
          );
          return Err("EBADF:cannot read file");
        }
      }
      let meta = std::fs::metadata(&canonical).map_err(|err| {
        log::debug!("kitty graphics: metadata failed for {canonical:?}: {err}");
        "EBADF:cannot read file"
      })?;
      if !meta.is_file() {
        log::debug!("kitty graphics: non-regular file {canonical:?}");
        return Err("EBADF:cannot read file");
      }
      let mut file = std::fs::File::open(&canonical)
        .map_err(|_| "EBADF:cannot read file")?;
      if command.offset > 0 {
        file
          .seek(SeekFrom::Start(u64::from(command.offset)))
          .map_err(|_| "EBADF:cannot read file")?;
      }
      let mut data = Vec::new();
      file
        .take(limit as u64)
        .read_to_end(&mut data)
        .map_err(|_| "EBADF:cannot read file")?;
      if command.medium == b't' {
        let _ = std::fs::remove_file(&canonical);
      }
      if command.size > 0 && data.len() < command.size as usize {
        log::debug!(
          "kitty graphics: short file read ({} < {}) for {canonical:?}",
          data.len(),
          command.size
        );
        return Err("EBADF:cannot read file");
      }
      if data.len() > MAX_IMAGE_BYTES {
        return Err("EFBIG:image too large");
      }
      Ok(data)
    }
    b's' => {
      let fd = rustix::shm::open(
        path,
        rustix::shm::OFlags::RDONLY,
        rustix::fs::Mode::empty(),
      )
      .map_err(|_| "EBADF:cannot open shared memory")?;
      let mut file = std::fs::File::from(fd);
      if command.offset > 0 {
        file
          .seek(SeekFrom::Start(u64::from(command.offset)))
          .map_err(|_| "EBADF:cannot read shared memory")?;
      }
      let mut data = Vec::new();
      let result = file.take(limit as u64).read_to_end(&mut data);
      let _ = rustix::shm::unlink(path);
      result.map_err(|_| "EBADF:cannot read shared memory")?;
      if command.size > 0 && data.len() < command.size as usize {
        return Err("EBADF:cannot read shared memory");
      }
      if data.len() > MAX_IMAGE_BYTES {
        return Err("EFBIG:image too large");
      }
      Ok(data)
    }
    _ => Err("EINVAL:unknown transmission medium"),
  }
}

#[cfg(not(unix))]
pub(crate) fn read_medium(
  _command: &Command,
  _name: &[u8],
) -> Result<Vec<u8>, &'static str> {
  Err("EINVAL:unsupported transmission medium")
}

#[cfg(test)]
mod tests {
  use super::*;

  #[cfg(unix)]
  #[test]
  fn temporary_files_are_read_from_the_temp_dir_and_removed() {
    let dir = std::env::temp_dir();
    let path = dir.join(format!(
      "tty-graphics-protocol-dekit-test-{}",
      std::process::id()
    ));
    std::fs::write(&path, [1u8, 2, 3]).unwrap();
    let command = Command::parse(b"a=T,t=t,f=24,s=1,v=1").unwrap();
    let data = read_medium(&command, path.to_string_lossy().as_bytes());
    assert_eq!(data, Ok(vec![1, 2, 3]));
    assert!(!path.exists(), "a temporary file is consumed");
    // Elsewhere, or named otherwise, it is refused with the same error
    // as a missing file and left alone.
    let missing = dir.join(format!(
      "tty-graphics-protocol-missing-{}",
      std::process::id()
    ));
    let missing_err =
      read_medium(&command, missing.to_string_lossy().as_bytes()).unwrap_err();
    assert_eq!(missing_err, "EBADF:cannot read file");
    let other = dir.join(format!("dekit-test-{}", std::process::id()));
    std::fs::write(&other, [1u8]).unwrap();
    assert_eq!(
      read_medium(&command, other.to_string_lossy().as_bytes()),
      Err(missing_err)
    );
    assert!(other.exists());
    std::fs::remove_file(&other).unwrap();
    // A symlink inside temp dir is refused with the same error and its
    // target left alone.
    let target =
      dir.join(format!("dekit-symlink-target-{}", std::process::id()));
    let link = dir.join(format!(
      "tty-graphics-protocol-symlink-{}",
      std::process::id()
    ));
    std::fs::write(&target, [9u8, 8, 7]).unwrap();
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert_eq!(
      read_medium(&command, link.to_string_lossy().as_bytes()),
      Err(missing_err)
    );
    assert!(target.exists(), "symlink target must not be deleted");
    std::fs::remove_file(&link).unwrap();
    std::fs::remove_file(&target).unwrap();
    // Directories are refused for t=f with the same uniform error.
    let file_cmd = Command::parse(b"a=T,t=f,f=24,s=1,v=1").unwrap();
    assert_eq!(
      read_medium(&file_cmd, dir.to_string_lossy().as_bytes()),
      Err(missing_err)
    );
  }

  #[test]
  fn parses_control_data() {
    let cmd = Command::parse(b"a=T,f=24,s=2,v=1,i=7,p=3,z=-1,C=1,q=2").unwrap();
    assert_eq!(cmd.action, b'T');
    assert_eq!(cmd.format, 24);
    assert_eq!((cmd.width, cmd.height), (2, 1));
    assert_eq!((cmd.id, cmd.placement), (7, 3));
    assert_eq!(cmd.z, -1);
    assert!(cmd.cursor_stay);
    assert_eq!(cmd.quiet, 2);
    assert_eq!(cmd.extra, "f=24,s=2,v=1,p=3,z=-1,C=1");
    assert!(Command::parse(b"a").is_err());
    assert!(Command::parse(b"i=x").is_err());
    assert!(Command::parse(b"o=x").is_err());
    assert!(Command::parse(b"o=z").unwrap().zlib);
    let rel = Command::parse(b"a=p,i=2,p=5,P=1,Q=3,H=-2,V=4").unwrap();
    assert!(rel.is_relative());
    assert_eq!((rel.parent_id, rel.parent_placement), (1, 3));
    assert_eq!((rel.offset_cols, rel.offset_rows), (-2, 4));
    let defaults = Command::parse(b"").unwrap();
    assert_eq!(defaults.action, b't');
    assert_eq!(defaults.format, 32);
    assert_eq!(defaults.medium, b'd');
  }
}
