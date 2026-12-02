use std::path::Path;

use rquickjs::{Ctx, Exception, Object, Value, function::Opt};

use crate::js::rquickjs_ext::ObjectExt;

async fn exec_fn<'js>(
  ctx: Ctx<'js>,
  cmd: String,
  Opt(args): Opt<Vec<String>>,
  Opt(opts): Opt<Value<'js>>,
) -> rquickjs::Result<Object<'js>> {
  let mut command = tokio::process::Command::new(&cmd);
  command.args(args.unwrap_or_default());
  if let Some(opts) = opts {
    exec_options(&ctx, &mut command, opts)?;
  }
  let output = command.output().await.map_err(|e| {
    Exception::throw_message(&ctx, &format!("process.exec: {e}"))
  })?;
  let result = Object::new(ctx.clone())?;
  result.set(
    "stdout",
    String::from_utf8_lossy(&output.stdout).into_owned(),
  )?;
  result.set(
    "stderr",
    String::from_utf8_lossy(&output.stderr).into_owned(),
  )?;
  result.set("code", output.status.code().unwrap_or(-1))?;
  Ok(result)
}

/// `{cwd, env}`: where the program runs, and what changes in the
/// environment it inherits, a null value removing a variable as a task's
/// `env` does. Anything else is a mistake, so it throws.
fn exec_options<'js>(
  ctx: &Ctx<'js>,
  command: &mut tokio::process::Command,
  opts: Value<'js>,
) -> rquickjs::Result<()> {
  let type_error =
    |msg: String| Exception::throw_type(ctx, &format!("process.exec: {msg}"));
  if opts.is_undefined() || opts.is_null() {
    return Ok(());
  }
  let Some(opts) = opts.as_object() else {
    return Err(type_error("options must be an object".into()));
  };
  for entry in opts.props::<String, Value>() {
    let (key, value) = entry?;
    if value.is_undefined() {
      continue;
    }
    match key.as_str() {
      "cwd" => {
        let Some(cwd) = value.as_string() else {
          return Err(type_error("cwd must be a string".into()));
        };
        let cwd = cwd.to_string()?;
        // Spawning in a missing directory fails as a missing program
        // does, "No such file or directory", which points at the wrong
        // one.
        if !Path::new(&cwd).is_dir() {
          return Err(Exception::throw_message(
            ctx,
            &format!("process.exec: cwd is not a directory: {cwd}"),
          ));
        }
        command.current_dir(cwd);
      }
      "env" => {
        let Some(env) = value.as_object() else {
          return Err(type_error("env must be an object".into()));
        };
        for entry in env.props::<String, Value>() {
          let (name, value) = entry?;
          if value.is_null() || value.is_undefined() {
            command.env_remove(&name);
          } else if let Some(value) = value.as_string() {
            command.env(&name, value.to_string()?);
          } else {
            return Err(type_error(format!(
              "env.{name} must be a string, or null to remove it"
            )));
          }
        }
      }
      _ => {
        return Err(type_error(format!(
          "unknown option {key:?}, expected cwd or env"
        )));
      }
    }
  }
  Ok(())
}

pub fn init(ctx: Ctx<'_>) -> rquickjs::Result<Object<'_>> {
  let obj = Object::new(ctx.clone())?;

  obj.def_fn_async("exec", exec_fn)?;

  obj.def_fn("cwd", || -> String {
    std::env::current_dir()
      .map(|p| p.to_string_lossy().to_string())
      .unwrap_or_default()
  })?;

  obj.def_fn("exit", |Opt(code): Opt<i32>| -> () {
    std::process::exit(code.unwrap_or(0))
  })?;

  obj.set("argv", std::env::args().collect::<Vec<String>>())?;
  obj.set("pid", std::process::id())?;

  Ok(obj)
}
