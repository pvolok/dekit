---
title: dekit update
cli: dekit update
order: 17
related: [cli/runner/upgrade, config/kernel, start/getting-started]
---

Updates the dekit you ran and then switches its running runners to the new
version. Their tasks keep running and attached terminals stay attached.
It runs the install script again, into the directory of this binary.
A dekit installed another way, such as with a package manager, is updated
that way; then |cli/runner/upgrade| with `--all` switches the runners.

The last step is |cli/runner/upgrade| with `--all`. Runners on another
binary, such as a project with a `kernel:` pin (|config/kernel|), stay on
that binary. Running `update` again when nothing is new changes nothing.

A version installs that release instead of the latest, which is also the
way back from a bad one. `canary` is the latest build of the main branch.

:::callout note title="Windows"
Runners keep their version until they restart: |cli/down|, then |cli/up|.
:::

If `update` itself fails, install again as in |start/getting-started|.

## From the console

`<U>` in the console, a click on the version in its header, or "Update
dekit" in its menus shows what there is to update: the console's own dekit
and each running runner. The latest release is looked up then, and only
then. `<CR>` installs the release, switches the runners with their tasks
running, and opens the console again in the new dekit. `<Space>` leaves
a runner out.

The console returns to the active tab and keeps the tabs in order. It
opens at once, and each tab connects to its project by itself: you can
switch tabs meanwhile. Each tab reopens on its project and selected task
or group, including in the all-projects view. A project that doesn't
answer in time is unavailable and its tab drops out; if none is
left, the console opens with no project. The all-projects view keeps
showing the projects it can reach. Each tab starts with focus on the
list. Zoom, folds, scroll position and the last closed tab reset.

A runner that can't switch live stays as it is, and is offered a restart:
that stops its tasks, then starts them as |cli/down| and |cli/up| do, with
the environment of this console, whichever project they are of. One
whose folder was deleted can't start again, so it is offered a stop.

A release is installed for a dekit from the install script. One from npm,
pip or cargo shows the command that updates it, and one you build looks
for no release: once a new dekit is at its path, `<U>` and `<CR>` do the
rest. Other consoles stay on the dekit they run until you do the same
there.

:::usage

```sh
dekit update
dekit update 1.2.3
dekit update canary
```
