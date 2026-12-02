---
title: std.process
summary: Run commands, and read the script's own arguments and identity.
related: [js, js/dekit]
order: 50
---

`exec` runs a program directly, without a shell, and waits for it to
finish. The program is not a task; for long-running work, add a task with
|js/dekit| instead.

```js
const { stdout, code } = await std.process.exec("git", ["rev-parse", "HEAD"]);
if (code !== 0) std.process.exit(1);
std.log(stdout.trim());
```

The program inherits the script's working directory and environment.
`cwd` runs it elsewhere; a relative path is taken from the script's
working directory, and one that is not a directory throws. `env` changes
variables for the program only, as a task's `env` does: a string sets
one, and `null` removes it. The `PATH` in `env` is the one the program
is looked up in. An unknown option or a value of the wrong type throws.

```js
await std.process.exec("cargo", ["build", "--release"], {
  cwd: "server",
  env: { CARGO_TARGET_DIR: "/tmp/server-target", RUSTFLAGS: null },
});
```

:::fields kind=js
- key: std.process.exec
  signature: "(cmd: string, args?: string[], opts?: {cwd, env}) => Promise<{stdout, stderr, code}>"
  desc: Run a program and return its output and exit code (-1 when killed by a signal). `cwd` and `env` are below.
- key: std.process.cwd
  signature: "() => string"
  desc: The current working directory.
- key: std.process.exit
  signature: "(code?: number) => never"
  desc: Exit the script right away with a status, 0 by default.
- key: std.process.argv
  signature: "readonly string[]"
  desc: The command line, starting with the dekit binary and the script path.
- key: std.process.pid
  signature: "readonly number"
  desc: The script's process id.
:::
