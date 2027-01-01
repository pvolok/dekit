---
title: dekit attach
cli: dekit attach
order: 1
related: [cli, config/user, cli/screen]
---

Attaches your terminal to a task's screen. With no target it opens the
console: the task list next to the selected task's terminal. With a task
path you get that task's screen alone.

## Tabs

The console opens with one tab. Press `<C-a>bc` to copy it immediately
to its right, or `<C-a>bC` to start at the first row of the current
project in a new tab at the end. Both put focus on the task list.
Each tab remembers its project view, selection, folds, list scroll,
focus and zoom. Tasks keep running on the same runner. Restarting a
task in one tab restarts it everywhere.

With multiple tabs, the header shows their numbers, projects and
selections. Click a tab to select it or `+` to open a clean tab for
the current project at the end. A `!` marks a selected task asking for
attention in a background tab. The arrows `‹` and `›` show where more
tabs are off screen.

These shortcuts work from the task list and the terminal.

- `<C-a>1` through `<C-a>9` select a tab by position.
- `<C-a>t1` through `<C-a>t9` select a task.
- `<C-a>bn` and `<C-a>bp` cycle forward and back.
- `<C-a>bb` returns to the previously focused tab.
- `<C-a>bx` closes the active tab.
- `<C-a>bu` restores the last closed tab in its original position.

Press `<C-a>bm` to enter move mode. Use `h` and `l` to move the highlighted
tab left and right, and `j` and `k` to highlight the next and previous
tabs. The order changes immediately. The terminal stays on the original
tab until you press Enter or Esc to switch to the highlighted tab.
If the highlighted tab disappears, the highlight returns to the
visible tab.

The console pauses input if the focused project stops unexpectedly,
fails to reconnect, or a project disappears during a move and leaves
only one tab. It also does when another project or tab takes the focus
while a menu, a dialog or a half-typed shortcut is open. A dialog of a
project that another tab still shows stays open, and input pauses once it
closes. Press Esc to continue.

A tab closes when its project stops. The last one stays open without a
project, and the console keeps running: press `<P>` to open another.

Tabs belong to this console session. Closing the last tab detaches
the console and leaves the runners running.

## Projects and tasks

Press `<P>` in the task list or `<C-a>s` anywhere to switch projects in
the active tab. With one tab you can also click the project name in the
header. The new project's runner starts if needed. The project you
leave keeps running.

`<A>` in the task list or `<C-a>op` anywhere shows every
running project at once. The list title shows the count, as in
`Projects (3)`. Each project's tasks sit under a row like `web ───── 2/3`,
its name in color and in bold while the project is open. The projects
are listed by name, and one that starts later is added in its place.
Running the command again goes back to the selected project.

A `●` after a project name means its tasks and config differ. In the
single-project view the dot appears in the task list title. Click it
to review changes on disk and in the console (|cli/reload|). A red
`×` means the config could not load. Click it to see the error.

The tasks are in the order of `dekit.yaml`, as |cli/ls| prints them.
A task like `web/dev` sits under a `web/` group, placed where the
first of its tasks comes and shown as `web/…` while collapsed. A
group's row shows how many of its tasks are ready, a service once its
ready check passes and a job once it is done, as `2/3`. It is red when
a task in it failed or is blocked, else yellow while one is on its way,
green when all are ready. `<h>` and `<l>` collapse and expand it, as
does a click, and starting, stopping, or restarting it acts on every
task in it.

The runner is started if it is not running, with no tasks (|cli/up|
starts them); `--no-start` fails instead. In the console, `q` opens the quit
dialog. Press `s` to save and stop the focused runner, `x` to stop it
without saving, or `d` to leave everything running. `Q` does what `s`
does without asking. Each closes the whole console, whatever its other
tabs show; their projects keep running. In a tab with no project `q`
and `Q` ask whether to detach if there are other tabs, else close the
console. The other keys are in |config/user|.

The console runs in `dekit`, not in the runner: it talks to the runner
as any client does. A runner older than the console can't be shown:
the console asks you to bring it up to date with |cli/runner/upgrade|.
`<U>` updates dekit, the runners and the console: |cli/update|.

`--name` makes the terminal a view, so another program can show a
different task in it without the terminal closing: |cli/view|. A view
stays attached when its task is removed, keeping the last screen until
it is switched; `--stay` does the same without a name. `q` or Ctrl-C
leaves then.

:::usage

```sh
dekit attach
dekit attach web
dekit attach --no-start
dekit attach web --name editor
```
