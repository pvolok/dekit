//! How a task's program is found and its command line written on Windows.
//!
//! CreateProcess looks a bare name up in dekit's own directory, dekit's
//! working directory and dekit's PATH, and only tries `.exe`. A task wants
//! its own `cwd` and PATH (with `add_path`), and every PATHEXT extension,
//! so `npm` finds `npm.cmd` (#174).

use std::{
  io,
  path::{Path, PathBuf},
};

const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

/// The program to start and the command line to start it with.
#[derive(Debug, Eq, PartialEq)]
pub struct Launch {
  pub app: PathBuf,
  pub cmdline: String,
  /// `app` is `cmd`, running a batch file.
  pub batch: bool,
}

/// Where `prog` is: a path (it has a separator) from `cwd`, a bare name
/// on `path`, then in the system directories. A bare name is not looked
/// for in `cwd`.
pub fn find_program(
  prog: &str,
  cwd: &Path,
  path: Option<&str>,
  pathext: Option<&str>,
) -> io::Result<PathBuf> {
  let exts = extensions(pathext);
  let not_found = |msg: String| io::Error::new(io::ErrorKind::NotFound, msg);
  if prog.is_empty() {
    return Err(not_found("no program given".into()));
  }
  let as_path = Path::new(prog);
  if as_path.components().count() != 1 || as_path.has_root() {
    return with_extensions(&cwd.join(as_path), &exts).ok_or_else(|| {
      not_found(format!("{} not found", cwd.join(prog).display()))
    });
  }

  let mut dirs: Vec<PathBuf> =
    path.map_or_else(Vec::new, |p| std::env::split_paths(p).collect());
  if let Some(root) = std::env::var_os("SystemRoot") {
    let root = PathBuf::from(root);
    dirs.push(root.join("System32"));
    dirs.push(root);
  }
  let found = dirs
    .iter()
    .filter(|dir| !dir.as_os_str().is_empty())
    .find_map(|dir| with_extensions(&cwd.join(dir).join(prog), &exts));
  if let Some(found) = found {
    return Ok(found);
  }
  match with_extensions(&cwd.join(prog), &exts) {
    Some(local) => Err(not_found(format!(
      "not found on PATH; {} is in the task's directory, run it as ./{prog}",
      local.display()
    ))),
    None => Err(not_found("not found on PATH".into())),
  }
}

fn extensions(pathext: Option<&str>) -> Vec<String> {
  pathext
    .filter(|p| !p.trim().is_empty())
    .unwrap_or(DEFAULT_PATHEXT)
    .split(';')
    .map(str::trim)
    .filter(|ext| ext.starts_with('.') && ext.len() > 1)
    .map(str::to_ascii_lowercase)
    .collect()
}

/// `base` itself if it has an extension, else `base` with each of `exts`
/// appended. A file without an extension is not something Windows runs.
fn with_extensions(base: &Path, exts: &[String]) -> Option<PathBuf> {
  if base.extension().is_some() && base.is_file() {
    return Some(base.to_path_buf());
  }
  exts.iter().find_map(|ext| {
    let mut file = base.as_os_str().to_owned();
    file.push(ext);
    let file = PathBuf::from(file);
    file.is_file().then_some(file)
  })
}

/// How `app`, found for the task's `args`, is started: directly, or a
/// batch file through `cmd`, at `comspec`.
pub fn launch(
  app: PathBuf,
  args: &[String],
  comspec: &Path,
) -> io::Result<Launch> {
  let is_batch = app.extension().is_some_and(|ext| {
    ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat")
  });
  if is_batch {
    return Ok(Launch {
      cmdline: batch_command_line(&app, args)?,
      app: comspec.to_path_buf(),
      batch: true,
    });
  }
  let app_str = app.to_string_lossy();
  if app_str.contains('"') {
    return Err(invalid("a program path cannot contain `\"`"));
  }
  let mut cmdline = String::new();
  // argv[0] has no escapes: always quoted.
  cmdline.push('"');
  cmdline.push_str(&app_str);
  cmdline.push('"');
  for arg in args {
    cmdline.push(' ');
    push_arg(&mut cmdline, arg);
  }
  Ok(Launch {
    app,
    cmdline,
    batch: false,
  })
}

/// One argument, read back by the MSVC runtime's rules: quoted if it is
/// empty or has whitespace, `"` escaped, backslashes doubled before a `"`.
fn push_arg(cmdline: &mut String, arg: &str) {
  let quote = arg.is_empty() || arg.contains([' ', '\t', '\n', '\x0b']);
  if quote {
    cmdline.push('"');
  }
  let mut backslashes = 0;
  for c in arg.chars() {
    if c == '\\' {
      backslashes += 1;
    } else {
      if c == '"' {
        cmdline.extend(std::iter::repeat_n('\\', backslashes + 1));
      }
      backslashes = 0;
    }
    cmdline.push(c);
  }
  if quote {
    cmdline.extend(std::iter::repeat_n('\\', backslashes));
    cmdline.push('"');
  }
}

/// `cmd` reads a batch file's arguments by its own rules, which expand
/// `%VAR%` and treat `&|<>^` as operators (CVE-2024-24576). Each argument
/// is quoted where it has anything but known-safe characters, `"` doubled
/// and `%` defused; a line break, which would end the command, is refused.
fn batch_command_line(script: &Path, args: &[String]) -> io::Result<String> {
  let script = script.to_string_lossy();
  if script.contains('"') || script.ends_with('\\') {
    return Err(invalid(
      "a batch file path cannot contain `\"` or end in `\\`",
    ));
  }
  // `/c` strips the outermost quotes.
  let mut cmdline = format!("cmd.exe /e:ON /v:OFF /d /c \"\"{script}\"");
  for arg in args {
    if arg.contains(['\r', '\n', '\0']) {
      return Err(invalid("a batch file argument cannot contain a line break"));
    }
    cmdline.push(' ');
    push_batch_arg(&mut cmdline, arg);
  }
  cmdline.push('"');
  Ok(cmdline)
}

fn push_batch_arg(cmdline: &mut String, arg: &str) {
  const UNQUOTED: &str = r"#$*+-./:?@\_";
  let quote = arg.is_empty()
    || arg.ends_with('\\')
    || arg.chars().any(|c| {
      (c.is_ascii() && !(c.is_ascii_alphanumeric() || UNQUOTED.contains(c)))
        || c.is_control()
    });
  if quote {
    cmdline.push('"');
  }
  let mut backslashes = 0;
  for c in arg.chars() {
    if c == '\\' {
      backslashes += 1;
    } else {
      if c == '"' {
        cmdline.extend(std::iter::repeat_n('\\', backslashes));
        cmdline.push('"');
      } else if c == '%' {
        // `%cd:~,%` expands to nothing, so `%VAR%` stays as typed.
        cmdline.push_str("%%cd:~,");
      }
      backslashes = 0;
    }
    cmdline.push(c);
  }
  if quote {
    cmdline.extend(std::iter::repeat_n('\\', backslashes));
    cmdline.push('"');
  }
}

fn invalid(msg: &str) -> io::Error {
  io::Error::new(io::ErrorKind::InvalidInput, msg.to_string())
}

#[cfg(test)]
mod tests {
  use super::*;

  struct TempDir(PathBuf);
  impl TempDir {
    fn new(name: &str) -> Self {
      let dir = std::env::temp_dir()
        .join(format!("dekit_cmdline_{name}_{}", std::process::id()));
      let _ = std::fs::remove_dir_all(&dir);
      std::fs::create_dir_all(&dir).unwrap();
      TempDir(dir)
    }
    fn file(&self, rel: &str) -> PathBuf {
      let file = self.0.join(rel);
      std::fs::create_dir_all(file.parent().unwrap()).unwrap();
      std::fs::write(&file, "").unwrap();
      file
    }
  }
  impl Drop for TempDir {
    fn drop(&mut self) {
      let _ = std::fs::remove_dir_all(&self.0);
    }
  }

  fn line(args: &[&str]) -> String {
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    launch(
      PathBuf::from(r"C:\bin\app.exe"),
      &args,
      Path::new("cmd.exe"),
    )
    .unwrap()
    .cmdline
  }

  #[test]
  fn relative_paths_are_from_the_task_cwd() {
    let dir = TempDir::new("relative");
    let script = dir.file(r"bin\windows\start.bat");
    let exe = dir.file("tool.exe");
    let cwd = &dir.0;
    assert_eq!(
      find_program("./bin/windows/start.bat", cwd, None, None).unwrap(),
      cwd.join("./bin/windows/start.bat")
    );
    assert!(script.is_file());
    assert_eq!(
      find_program(r".\tool", cwd, None, None).unwrap(),
      cwd.join(r".\tool.exe")
    );
    assert_eq!(
      find_program(&exe.to_string_lossy(), Path::new(r"C:\"), None, None)
        .unwrap(),
      exe
    );
  }

  #[test]
  fn bare_names_search_the_tasks_path_with_pathext() {
    let dir = TempDir::new("path");
    let first = dir.0.join("first");
    let second = dir.0.join("second");
    dir.file(r"second\fake-npm.cmd");
    dir.file(r"first\tool.exe");
    dir.file(r"second\tool.exe");
    let path = std::env::join_paths([&first, &second]).unwrap();
    let path = path.to_str();
    let cwd = Path::new(r"C:\");
    assert_eq!(
      find_program("fake-npm", cwd, path, None).unwrap(),
      second.join("fake-npm.cmd")
    );
    assert_eq!(
      find_program("tool", cwd, path, None).unwrap(),
      first.join("tool.exe")
    );
    assert_eq!(
      find_program("tool.exe", cwd, path, None).unwrap(),
      first.join("tool.exe")
    );
    // PATHEXT decides which extensions are tried.
    let err = find_program("fake-npm", cwd, path, Some(".EXE")).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
  }

  #[test]
  fn bare_names_are_not_run_from_cwd() {
    let dir = TempDir::new("cwd");
    dir.file("local-tool.exe");
    let err = find_program("local-tool", &dir.0, Some(""), None).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    assert!(err.to_string().contains("./local-tool"), "{err}");
    let err = find_program("missing-tool", &dir.0, Some(""), None).unwrap_err();
    assert_eq!(err.to_string(), "not found on PATH");
  }

  #[test]
  fn system_programs_are_found_without_path() {
    let cmd = find_program("cmd", Path::new(r"C:\"), None, None).unwrap();
    assert!(cmd.ends_with("cmd.exe"), "{}", cmd.display());
  }

  #[test]
  fn args_are_quoted_for_the_msvc_runtime() {
    assert_eq!(line(&[]), r#""C:\bin\app.exe""#);
    assert_eq!(line(&["a", "b c"]), r#""C:\bin\app.exe" a "b c""#);
    assert_eq!(line(&[""]), r#""C:\bin\app.exe" """#);
    assert_eq!(line(&[r#"say "hi""#]), r#""C:\bin\app.exe" "say \"hi\"""#);
    assert_eq!(line(&[r#"a\"b"#]), r#""C:\bin\app.exe" a\\\"b"#);
    assert_eq!(line(&[r"C:\a b\"]), r#""C:\bin\app.exe" "C:\a b\\""#);
    assert_eq!(line(&[r"C:\ab\"]), r#""C:\bin\app.exe" C:\ab\"#);
  }

  #[test]
  fn batch_files_run_through_cmd() {
    let args: Vec<String> = ["run", "a b", "%PATH%", "x&y", r#"q"t"#, ""]
      .iter()
      .map(|a| a.to_string())
      .collect();
    let l = launch(
      PathBuf::from(r"C:\nodejs\npm.CMD"),
      &args,
      Path::new(r"C:\Windows\System32\cmd.exe"),
    )
    .unwrap();
    assert_eq!(l.app, PathBuf::from(r"C:\Windows\System32\cmd.exe"));
    assert!(l.batch);
    assert_eq!(
      l.cmdline,
      r#"cmd.exe /e:ON /v:OFF /d /c ""C:\nodejs\npm.CMD" run "a b" "%%cd:~,%PATH%%cd:~,%" "x&y" "q""t" """"#
    );
    let err = launch(
      PathBuf::from(r"C:\x.bat"),
      &["a\nb".to_string()],
      Path::new("cmd.exe"),
    )
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
  }
}
