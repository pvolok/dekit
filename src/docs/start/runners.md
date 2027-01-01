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
`dekit.yaml`: a config task changed here is marked `•`. They last as long
as the runner's saved tasks do. To keep a change for good, or share it,
save it (|start/runners#saving|), or make it in `dekit.yaml` and reload:
once the file says the same, the mark goes away, and a task added here
that the file now has at its path becomes the file's. Click the `●` in
the task list title or next to the project name, or choose "Config
changes" in the menus, to list the changes. Press `y` to copy them for
an agent. |cli/tasks-diff| prints the same, and |cli/tasks-dump| the
tasks whole, as a config.

A task moved to another path, or renamed, is still the one its entry in
the config makes, and takes what changes there. The deps on it follow it.
Save it, or change its key in the config, to keep the new path.

What you set on a task lies over what the config says, until you reset it.
In the dialog, a value that comes from the config is
dim; change it and it is set on the task, even if to the same value, so
the config no longer decides it. An emptied field means none. `<C-r>`
resets the field to the config's value: on an environment variable just
that one, on the empty row after them all of them. The values of variables
are hidden; `<Space>` on one, or a click, shows it.

`<M-e>` or `<C-x><C-e>` opens the field in your editor, inside the
dialog: `$VISUAL`, else `$EDITOR`, else `vi`. Save and quit to take the
text back on one line: a line that ends in `\` goes on with the next, as
in the shell, and other line breaks become spaces. Quit with an error, as
vim's `:cq`, to leave the field as it was. Editors that open a window of
their own need to wait for it to close, as `code --wait` does.

A duplicate is a task of its own: it has what the original has at that
moment, and nothing done to the original later changes it.

A dep stays on a task's path. While no task is there, there is nothing to
wait for; a task that comes to the path later is waited for again.

The same dot marks changes on disk. Click it to choose which changes
to take. If `dekit.yaml` cannot load, click the red `×` to see why.

Script tasks (`script:` in `dekit.yaml`) get `DEKIT_RUNNER_ROOT` and
`DEKIT_RUNNER_KIND` in their environment, so the script talks to the runner
that started it.

## Saving to dekit.yaml {#saving}

"Save to dekit.yaml" in the menus, or `s` in the config changes, lists
what can be written to the file: the tasks and folders you added, removed,
or moved, the settings you changed, and the order of the list. `<Space>` leaves one out, and `<CR>`
saves the rest. A project without a `dekit.yaml` gets one. Nothing is
written unless you save.

A changed setting is saved only where the file has it plainly: the task
with one setting per line, and the old value whole on its line, with no
comment after it. One the file does not have yet is added. A task's
settings are saved together or not at all. Edit the others in the file.

A task added here is saved whole. The values of environment variables go
into the file as they are, and the list names the variables, so mind what
you commit.

Comments and everything else in the file stay as they are. Comments right
above a task move with it. A renamed task is renamed in the `deps` of the
others too.

dekit leaves out what it can't be sure of, and says why:

- a setting that is computed with `!js`, uses a YAML anchor, or spans lines
- a `stop` or `log` that `defaults` have too, and an `env` taken away whole
- a task from a file under `load`, as only `dekit.yaml` is written
- a renamed task that a `!js` value or a loaded file has in its `deps`
- a removed task that another one still depends on
- a task that a hook (|config/hooks|) names by the path it had
- an order that lists a loaded file's tasks among those of `dekit.yaml`

If `dekit.yaml` has changes that are not loaded, reload first. Names
outside the config, in scripts or key bindings, are yours to change.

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
