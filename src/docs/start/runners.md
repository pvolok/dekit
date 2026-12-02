---
title: Runners
summary: Where a project's runner lives, how it is found, and the host runner for machine-wide tasks.
related: [cli/runner, start/targets, config/kernel]
order: 30
---

Every project has its own runner: a separate process that owns the
project's tasks, their terminals, and their logs, and outlives the
terminal you started it from. The CLI, the TUI, and scripts connect to it
over a socket. Each runner runs the dekit version selected for its project
(|config/kernel|).

## Finding the project

A command looks upward from the current directory for `dekit.yaml`, then
for a git repository, then for a `package.json`. A `dekit.yaml` wins even
when another marker is closer. `-C <dir>` names the root explicitly.

The console's runner list (`<P>`) also shows the projects you list in
the user config (|config/user|, |cli/project|), whether they run or not.

`up`, `start`, `restart`, `run`, `spawn`, and `attach` start the runner
when it is not running. The runner then starts only what the command
asks for; |cli/runner/start| starts it and nothing else.

## The host runner

Tasks that are yours rather than a project's, such as a database you
always want running, belong to the host runner. Its config is
`~/.config/dekit/host/dekit.yaml`. Name it with `host::` in a target or
`host` on `dekit up`, `dekit down`, or a `dekit runner` command. Inside
`~/.config/dekit/host`, commands use the host runner without that, the
way they use a project's runner inside the project. Anywhere else outside
a project dekit reports an error instead of falling back to it, so `down`
cannot stop machine-wide tasks by accident.

## Stopping a runner

`dekit down` stops the runner and saves its tasks and screens; the next
start brings them back idle, as they were, and `dekit up`, or `dekit` with
no command, starts the ones you had started. What changed in `dekit.yaml`
meanwhile comes in with |cli/reload|. `dekit runner stop` stops it without
saving, so the next start begins from `dekit.yaml`.

## Changing tasks in the console

The console adds, edits, duplicates, moves, and removes tasks: `<a>`,
`<e>`, `<C>`, `<J>`/`<K>` or dragging a row, and `<d>`; `<Space>` or a
right click opens a task's menu. These change the runner, not
`dekit.yaml`: a config task changed here is marked `•`, and the header
counts them. Clicking the count writes them back: dekit edits the file in
place, keeping its comments, and what it can't edit safely it hands to a
coding agent (`agent` in the user config, |config/user|) or copies as a
prompt. When `dekit.yaml` changes on disk the header says so; clicking it
opens the reload dialog.

Script tasks (`script:` in `dekit.yaml`) get `DEKIT_RUNNER_ROOT` and
`DEKIT_RUNNER_KIND` in their environment, so the script talks to the runner
that started it.

## Where dekit keeps its files {#files}

The runtime directory holds a record and a socket for each running
runner: `$XDG_RUNTIME_DIR/dekit`, or `dekit-<uid>` in the temporary
directory, on Unix, and `%LOCALAPPDATA%\dekit\run` on Windows. The data
directory holds what outlives a runner, such as the tasks `dekit down`
saved and the recent projects: `$XDG_DATA_HOME/dekit`, or
`~/.local/share/dekit`, on Unix, and `%LOCALAPPDATA%\dekit` on Windows.

`DEKIT_DATA_DIR` names the data directory itself, on every system; it
must be an absolute path. On Windows the runtime directory is `run`
inside it, so the variable also decides which runners a command finds.
A service with no profile of its own, such as one running as SYSTEM,
keeps its runners in a place it chooses, and an administrator who sets
the same value reaches them. A task inherits the variable from its
runner, except one with `session` (|config/tasks#run-as|), which gets the
signed-in user's environment.
