//! `dekit script.js`: the module runs to the end, `main` is optional, and
//! the `std` functions behave as the JavaScript docs say.

use std::ffi::OsStr;
use std::process::{Command, Output};

mod common;
use common::{DEKIT, TestRunner, TmpDir, stderr_of};

fn run(dir: &TmpDir, src: &str) -> Output {
  run_with(dir, src, &[])
}

fn run_with(dir: &TmpDir, src: &str, env: &[(&str, &OsStr)]) -> Output {
  let script = dir.path.join("script.js");
  std::fs::write(&script, src).unwrap();
  Command::new(DEKIT)
    .arg(&script)
    .current_dir(&dir.path)
    .env("XDG_RUNTIME_DIR", dir.path.join("run"))
    .env("XDG_CONFIG_HOME", dir.path.join("config"))
    .env("XDG_DATA_HOME", dir.path.join("data"))
    .envs(env.iter().copied())
    .output()
    .unwrap()
}

#[test]
fn a_script_without_main_exits_zero() {
  let dir = TmpDir::new("jsnomain");
  let out = run(&dir, "std.log('hi');\n");
  assert!(out.status.success(), "{}", stderr_of(&out));
  assert_eq!(stderr_of(&out), "hi\n");
  assert!(out.stdout.is_empty());
}

#[test]
fn config_reads_the_runner_environment_to_set_cwd() {
  let runner = TestRunner::new("jscwd");
  let cwd = runner.work.path.join("with spaces");
  std::fs::create_dir(&cwd).unwrap();
  std::fs::write(cwd.join("marker"), "").unwrap();
  std::fs::write(
    runner.work.path.join("check.js"),
    "if (!await std.fs.exists('marker')) throw new Error('wrong cwd');\n\
     if (std.env.get('DK_CONFIG_CWD') !== 'child') throw new Error('wrong task env');\n",
  )
  .unwrap();
  runner.yaml(
    r#"tasks:
  check:
    type: job
    script: check.js
    cwd: !js |
      std.path.join(std.env.get("DK_CONFIG_CWD"),
                    std.env.get("DK_CONFIG_SUBDIR") ?? "with spaces")
    env: {DK_CONFIG_CWD: child}
"#,
  );
  let out = runner
    .cmd(&["start", "check", "--wait", "--wait-timeout", "10s"])
    .env("DK_CONFIG_CWD", &runner.work.path)
    .env_remove("DK_CONFIG_SUBDIR")
    .output()
    .unwrap();
  assert!(out.status.success(), "{}", stderr_of(&out));
  runner.stop();
}

#[test]
fn top_level_await_runs_to_the_end_before_main() {
  let dir = TmpDir::new("jstla");
  let out = run(
    &dir,
    "await std.fs.exists('.');\n\
     std.log('top');\n\
     export async function main() {\n\
     await std.fs.exists('.');\n\
     std.log('main');\n\
     }\n",
  );
  assert!(out.status.success(), "{}", stderr_of(&out));
  assert_eq!(stderr_of(&out), "top\nmain\n");
}

#[test]
fn a_top_level_rejection_exits_one() {
  let dir = TmpDir::new("jsreject");
  let out = run(
    &dir,
    "await std.fs.exists('.');\n\
     throw new Error('boom');\n\
     export function main() { std.log('main ran'); }\n",
  );
  assert_eq!(out.status.code(), Some(1));
  let error = stderr_of(&out);
  assert!(error.contains("boom"), "{error}");
  assert!(!error.contains("main ran"), "{error}");
}

#[test]
fn a_main_that_is_not_a_function_fails() {
  let dir = TmpDir::new("jsbadmain");
  let out = run(&dir, "export const main = 1;\n");
  assert_eq!(out.status.code(), Some(1));
  let error = stderr_of(&out);
  assert!(error.contains("not a function"), "{error}");
}

#[test]
fn log_prints_any_value() {
  let dir = TmpDir::new("jslog");
  let out = run(
    &dir,
    "std.log(42, 1.5, true, null, undefined, 'text', {a: 1, b: ['x']}, [1, 2]);\n\
     const cycle = {};\n\
     cycle.self = cycle;\n\
     std.warn(cycle, 10n);\n\
     std.error(new TypeError('bad'));\n",
  );
  assert!(out.status.success(), "{}", stderr_of(&out));
  let stderr = stderr_of(&out);
  let lines: Vec<&str> = stderr.lines().collect();
  assert_eq!(
    lines[0],
    r#"42 1.5 true null undefined text {"a":1,"b":["x"]} [1,2]"#
  );
  assert_eq!(lines[1], "[object Object] 10");
  assert_eq!(lines[2], "TypeError: bad");
}

#[cfg(unix)]
#[test]
fn stat_follows_symlinks_and_reports_them() {
  let dir = TmpDir::new("jsstat");
  std::fs::write(dir.path.join("file.txt"), "hello").unwrap();
  std::os::unix::fs::symlink("file.txt", dir.path.join("link")).unwrap();
  let out = run(
    &dir,
    "for (const path of ['file.txt', 'link']) {\n\
     const stat = await std.fs.stat(path);\n\
     std.log(path, stat.size, stat.isFile, stat.isSymlink);\n\
     }\n",
  );
  assert!(out.status.success(), "{}", stderr_of(&out));
  assert_eq!(stderr_of(&out), "file.txt 5 true false\nlink 5 true true\n");
}

#[cfg(unix)]
#[test]
fn exists_is_false_only_for_missing_paths() {
  use std::os::unix::fs::PermissionsExt;

  let dir = TmpDir::new("jsexists");
  let locked = dir.path.join("locked");
  std::fs::create_dir(&locked).unwrap();
  std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o0))
    .unwrap();
  // Root is not stopped by the permissions.
  let denied = match std::fs::metadata(locked.join("file")) {
    Ok(_) => false,
    Err(err) => err.kind() == std::io::ErrorKind::PermissionDenied,
  };
  let out = run(
    &dir,
    "std.log(\n\
     await std.fs.exists('script.js'),\n\
     await std.fs.exists('missing'),\n\
     await std.fs.exists('script.js/under-a-file'),\n\
     );\n\
     try {\n\
     std.log(await std.fs.exists('locked/file'));\n\
     } catch (err) {\n\
     std.log(err.message);\n\
     }\n",
  );
  std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755))
    .unwrap();
  assert!(out.status.success(), "{}", stderr_of(&out));
  let stderr = stderr_of(&out);
  let lines: Vec<&str> = stderr.lines().collect();
  assert_eq!(lines[0], "true false false");
  if denied {
    assert!(lines[1].contains("Permission denied"), "{stderr}");
  }
}

/// The program in `exec` is dekit itself running `child.js`, which reports
/// what it was given, so the test runs the same on every system.
#[test]
fn exec_runs_the_program_in_cwd_with_env() {
  let dir = TmpDir::new("jsexec");
  std::fs::create_dir(dir.path.join("sub")).unwrap();
  std::fs::write(dir.path.join("sub/marker"), "").unwrap();
  std::fs::write(
    dir.path.join("sub/child.js"),
    "std.log(await std.fs.exists('marker'));\n\
     for (const name of ['DK_SET', 'DK_GONE', 'DK_KEPT']) {\n\
     std.log(name, std.env.get(name) ?? 'unset');\n\
     }\n",
  )
  .unwrap();
  let out = run_with(
    &dir,
    "const r = await std.process.exec(std.process.argv[0], ['child.js'], {\n\
     cwd: 'sub',\n\
     env: { DK_SET: 'set', DK_GONE: null },\n\
     });\n\
     std.log(r.code);\n\
     std.log(r.stderr.replaceAll('\\r', ''));\n",
    &[
      ("DK_GONE", OsStr::new("here")),
      ("DK_KEPT", OsStr::new("kept")),
    ],
  );
  assert!(out.status.success(), "{}", stderr_of(&out));
  assert_eq!(
    stderr_of(&out),
    "0\ntrue\nDK_SET set\nDK_GONE unset\nDK_KEPT kept\n\n"
  );
}

#[test]
fn exec_looks_the_program_up_in_the_path_from_env() {
  let dir = TmpDir::new("jsexecpath");
  let bin = dir.path.join("bin");
  std::fs::create_dir(&bin).unwrap();
  let name = format!("dk-copy{}", std::env::consts::EXE_SUFFIX);
  std::fs::copy(DEKIT, bin.join(&name)).unwrap();
  let out = run_with(
    &dir,
    "const env = { PATH: std.env.get('DK_BIN') };\n\
     const r = await std.process.exec('dk-copy', ['--version'], { env });\n\
     std.log(r.code, r.stdout.startsWith('dekit '));\n\
     try {\n\
     await std.process.exec('dk-copy', ['--version']);\n\
     std.log('found without it');\n\
     } catch (e) {\n\
     std.log('not found without it');\n\
     }\n",
    &[("DK_BIN", bin.as_os_str())],
  );
  assert!(out.status.success(), "{}", stderr_of(&out));
  assert_eq!(stderr_of(&out), "0 true\nnot found without it\n");
}

#[test]
fn exec_throws_on_options_it_does_not_take() {
  let dir = TmpDir::new("jsexecopts");
  let out = run(
    &dir,
    "const bad = [\n\
     'x', { cdw: 'sub' }, { cwd: 1 }, { cwd: 'missing' },\n\
     { env: 'A=1' }, { env: { A: 1 } },\n\
     ];\n\
     for (const opts of bad) {\n\
     try {\n\
     await std.process.exec(std.process.argv[0], ['--version'], opts);\n\
     std.log('ran');\n\
     } catch (e) {\n\
     std.log(String(e));\n\
     }\n\
     }\n\
     const ok = await std.process.exec(std.process.argv[0], ['--version'], {\n\
     cwd: undefined, env: undefined,\n\
     });\n\
     std.log(ok.code);\n",
  );
  assert!(out.status.success(), "{}", stderr_of(&out));
  assert_eq!(
    stderr_of(&out),
    "TypeError: process.exec: options must be an object\n\
     TypeError: process.exec: unknown option \"cdw\", expected cwd or env\n\
     TypeError: process.exec: cwd must be a string\n\
     Error: process.exec: cwd is not a directory: missing\n\
     TypeError: process.exec: env must be an object\n\
     TypeError: process.exec: env.A must be a string, or null to remove it\n\
     0\n"
  );
}
