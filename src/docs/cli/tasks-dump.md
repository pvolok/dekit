---
title: dekit tasks-dump
cli: dekit tasks-dump
order: 4
related: [cli/tasks-diff, cli/ls, start/targets, config/tasks]
---

Prints the tasks as they are now, as a config: what `dekit.yaml` in the
project's root would say to get the same tasks. With a target, only the
tasks it matches.

```yaml
tasks:
  db:
    cmd: [postgres, -D, .data/db]
    ready: {log: "ready to accept connections"}
  web/api:
    cmd: [cargo, run]
    cwd: web
    deps: [db]
    env:
      PORT: ••••
```

Each task is whole: what its config entry says, what `defaults` give it,
and what was set on it in the console, in one entry. `load`, `defaults`,
and `!js` are worked out, so this is the result and not how the files say
it; |cli/tasks-diff| shows only what to change in them. Tasks and deps
are written with their full paths, and other paths are from the project
root.

The values of environment variables are hidden. A dump to load or keep
needs `--env`, and then has the real values, so mind where it goes.

It has only the tasks: not the settings beside `tasks` in `dekit.yaml`,
and not which folders are collapsed. Tasks in other spaces are left out,
as a config has none. A dep can name a task the target left out, or one
that was removed.

With `--json` the same config is printed as JSON.

:::usage

```sh
dekit tasks-dump --env > dekit.copy.yaml
dekit tasks-dump 'web/**'
dekit tasks-dump api --env --json
```
