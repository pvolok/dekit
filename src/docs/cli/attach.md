---
title: dekit attach
cli: dekit attach
order: 1
related: [cli, config/user, cli/screen]
---

Attaches your terminal to a task's screen. With no target it opens the
console: the task list next to the selected task's terminal. With a task
path you get that task's screen alone.

The console shows one project's tasks at a time. `<P>`, or a click on
the project's name in the header, switches it to another project in
place, starting that project's runner if it is not running; the one
you leave keeps running. The console closes when the runner it shows
stops.

`toggle-all-projects`, in the commands menu (`<p>`), shows every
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
starts them); `--no-start` fails instead. In the console, `q` asks how
to quit: `q` again stops the runner like |cli/down|,
`x` stops it without saving like |cli/runner/stop|, and `d` leaves
everything running; each closes the console. `Q` stops the runner
without asking. The other keys are in |config/user|.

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
