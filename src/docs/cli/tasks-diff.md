---
title: dekit tasks-diff
cli: dekit tasks-diff
order: 4
related: [cli/tasks-dump, cli/reload, start/runners, config/tasks]
---

Shows how the tasks differ from the config, as the runner last loaded it:
what was set on a task in the console, what was removed here, and what
was added. Nothing is written to a file.

```
dekit.yaml
  ~ api
      cwd       services/api → services/api2
      env.PORT  changed (hidden)
  - old-worker

packages/web/tasks.yaml  (at web)
  ~ web/dev
      deps      [db] → [db, web/build]

Not in the config
  + web/lint
      cmd       [npm, run, lint]
      deps      [web/build]
```

Each task is under the file that has it, with `(at web)` when `load` puts
that file's tasks under a path. `~` is a task with settings changed here:
the config's value, then yours, and for one that was moved or renamed its
`path`. `-` is in the config and was removed here.
`+` is in no file, and is shown whole but for what `defaults` give it.
Tasks and deps are written with their full paths, and other paths are from
the project root. The order of the tasks and which folders are collapsed
are left out.

To keep the changes, save them from the console
(|start/runners#saving|), or edit the files and run |cli/reload|: what a file
says then is no longer a difference. |cli/tasks-dump| prints the tasks
whole instead.

The values of environment variables are hidden. `--env` shows them.
`--agent` prints the same for an agent that is to edit the config, with
what it has to know about the files; that text has the real values, so
mind where it goes. A command or any other setting is shown as it is.

In the console, click the `●` in the task list title or next to the
project name to see the tasks changed here alongside what `dekit.yaml`
has for |cli/reload|. Press `e` to show the values or `y` to copy the
text for an agent.

With `--json` the result is `{"tasks": [...]}`; each has `kind` (`changed`,
`removed`, or `added`), `path`, `file` and `at` when a file has it, and
`keys`, each `{key, config?, here?}`. A hidden value is `"••••"`, and a
variable that is unset is `null`.

:::usage

```sh
dekit tasks-diff
dekit tasks-diff --env
dekit tasks-diff --agent
dekit tasks-diff --json
```
