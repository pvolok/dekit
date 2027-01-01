---
title: User config
summary: Key bindings, TUI settings, and your projects in the user config.yaml, shared by every project.
related: [config, cli/attach, cli/project]
order: 50
---

Key bindings, TUI settings, and the list of your projects are yours, so
they live in your user config rather than in `dekit.yaml`: `~/.config/dekit/config.yaml`
(`$XDG_CONFIG_HOME/dekit/config.yaml` when that is set,
`%APPDATA%\dekit\config.yaml` on Windows). The console reads it when it
opens and reloads it when it changes. If the file has an error, dekit
warns and skips that part.

```yaml
tui:
  sidebar:
    title: Services
    width: 24
keymap:
  tasks:
    <C-r>: restart-task
    <C-d>: {action: scroll-down, n: 3, unit: line}
    e: null
    gg: {action: select-task, index: 0}
```

## TUI

:::fields kind=config
- key: tui.sidebar.title
  type: string
  default: Tasks
  desc: Title of the task list.
- key: tui.sidebar.width
  type: integer
  default: "30"
  desc: Width of the task list in columns.
- key: tui.tips.show
  type: boolean
  default: "true"
  desc: Show the key hints at the bottom. `<?>` toggles them.
- key: tui.zoom_tip
  type: boolean
  default: "true"
  desc: Show the hint line while a task is zoomed.
- key: tui.theme
  type: auto | dark | light
  default: auto
  desc: Console colors. `auto` follows the terminal's background (asked with OSC 11, else `COLORFGBG`), and is dark when neither says.
:::

### Events {#events}

`tui.on` binds what happens to a task to actions, as `keymap` binds
keys: an action, or a list of them, each run in turn. An action on a
task acts on the selected one, as from a key; given `task: $event`, it
acts on the task the event happened to: `{action: restart-task, task:
$event}`. `start-task`, `stop-task`, `kill-task`, `veto-task`,
`restart-task`, `force-restart-task`, `rename-task`, `duplicate-task`,
and `attention` take `task`.

Each console attached to the runner runs its bindings: with two open,
`restart-task` restarts the task twice.

:::fields kind=config
- key: tui.on.task-exit
  type: "binding | binding[]"
  default: "{if: {asked: false, ok: false}, do: {action: attention, task: $event}}"
  desc: A run ended. `{if, do}` runs `do`, an action or a list of them, for the ends `if` matches.
- key: tui.on.task-bell
  type: "binding | binding[]"
  default: "[bell, {action: attention, task: $event}]"
  desc: The task's terminal rang the bell or asked for attention.
- key: tui.on.task-notify
  type: "binding | binding[]"
  default: "[notify, {action: attention, task: $event}]"
  desc: The task's terminal sent a desktop notification.
:::

`if` takes `ok` (it exited with 0, and got ready in time), `asked` (it
was stopped, killed, or restarted, or the runner quit), and `kind`
(`service` or `job`); each one given must match. An event set here
takes the place of its defaults, and `null` leaves it none. Only runs
that end while the console follows the runner set anything off. To be
told when a task fails, and when a job is done:

```yaml
tui:
  on:
    task-exit:
      - if: {asked: false, ok: false}
        do: [bell, notify, {action: attention, task: $event}]
      - {if: {kind: job, ok: true}, do: notify}
    task-bell: null
```

`bell` rings the terminal's bell, and `notify` sends a desktop
notification through it (`{action: notify, title, body, urgency}`, each
optional; `urgency` is `low`, `normal`, or `critical`). Left out, they
come from the event: the task's name, and how the run ended or the
task's own notification. Both reach your terminal over SSH, as the
console runs there. `attention` marks the task `!` until it is shown.

## Projects

`projects` lists the projects you switch between, so the console's
runner list (`<P>`) can show them and open one whether or not its runner
is up. An entry is a project root, or a dir and `/*` for every dir in it:

```yaml
projects:
  - ~/dev/*
  - ~/oss/mprocs
```

Hidden dirs are left out. Entries are absolute or start with `~/`; the
home dir itself is `"~"`, quoted, since a bare `~` is YAML's null. A
project goes by its folder's name. |cli/project/list| shows what the
list comes to.

:::fields kind=config
- key: projects.*
  type: string
  desc: A project root, or `dir/*` for every dir in `dir`.
:::

In the console, `<P>` lists the runner in focus, then the projects, then
the other running runners. Picking one switches the console to it
(starting its runner if it is not up), or selects its group when
all-projects mode is on.

## Keymap

`keymap` holds tables of bindings by name. The focus picks one of four:
`tasks` when the task list has focus, `term` when the task's terminal
has focus, `term_copy` in copy mode, and `global`, which holds in all
three, over the focus's own. Each maps keys to an action: a name, or an
object with `action` and its fields. `null` removes a binding, and
`reset: true` drops a table's defaults.

Keys are written as in vim. A character is its key, and `<...>` names
the others: `<C-a>`, `<M-1>`, `<Down>`, `<F5>`, `<Space>`, `<lt>` for
`<`. A name without its `<>` is an error, not its letters. Quote a key
that YAML would read as something else: `"?"`.

On a non-Latin layout, a key that types no ASCII character and that no
binding takes counts as the key a US layout has in its place, when the
terminal says which that is (the kitty keyboard protocol's base-layout
key): `<C-ф>` on a Russian layout is `<C-a>`, and `я` is `z`. A binding
of the key as typed comes first, and an ASCII character is always the
key meant, so AZERTY's `<C-q>` stays `<C-q>`.

Several keys in a row are typed one after another: `gg`, `<C-w>v`.
Nothing times them out. The console waits for the next key, the hints
at the bottom show the keys that can follow, and any other key, `<Esc>`
for one, drops what was typed. So a table binds a key or the sequences
that start with it, not both: a binding takes the place of the ones it
starts and of the ones that start it. Of two such in one file the later
one stays, with a warning.

### Tables

Any other name in `keymap` is a table of your own. `open-table` opens a
table for the next binding, which comes from it alone; once that runs,
or a key it doesn't bind is typed, `<Esc>` for one, the focus's
tables are back.
An `open-table` in a `batch` opens the table with the batch's keys.
`send-opener`, in a table, sends the task the keys that opened it, and
`<opener>`, as a binding's keys, is those keys while the table is open.
A key the table binds itself comes first. So `<opener>: send-opener`
passes on whatever key opened the table.

By default `<C-a>` in `global` opens `leader`, whose keys work in the
task's terminal too, where every other key goes to the task:

:::commands
- cmd: <C-a><Tab>
  desc: toggle-focus, between the task list and the terminal
- cmd: <C-a>j, <C-a>k
  desc: next-task, prev-task
- cmd: <C-a>h, <C-a>l
  desc: focus-tasks, focus-term, as the two sit on screen
- cmd: <C-a>1 ... <C-a>9
  desc: "select-tab {index: 0} ... 8"
- cmd: <C-a>bc, <C-a>bC
  desc: copy-tab after this tab, new-tab at the end
- cmd: <C-a>bn, <C-a>bp, <C-a>bb
  desc: next-tab, prev-tab, last-tab (previously focused)
- cmd: <C-a>bx, <C-a>bu
  desc: close-tab, restore-tab
- cmd: <C-a>bm
  desc: move-tab, then h/l to move, j/k to select, Enter or Esc to finish
- cmd: <C-a>op, <C-a>oh
  desc: toggle-all-projects, toggle-keymap-window
- cmd: <C-a>t1 ... <C-a>t9
  desc: "select-task {index: 0} ... 8"
- cmd: <C-a>z
  desc: zoom
- cmd: "<C-a>["
  desc: copy-mode-enter
- cmd: "<C-a>:"
  desc: show-commands-menu
- cmd: <C-a>s
  desc: show-runner-select
- cmd: <C-a>?
  desc: toggle-keymap-window
- cmd: <C-a>d
  desc: detach
- cmd: <C-a>q
  desc: show-quit
- cmd: <C-a>t, then s, x, X, r, R, e, a, C, d, y
  desc: what the key does to the selected task in `tasks`, as `<C-a>tr` is restart-task
- cmd: <C-a><C-a>
  desc: "`<opener>: send-opener`, which sends `<C-a>` to the task"
:::

To open `leader` with another key, bind that key in its place. A table
can be opened from several places, as `<Space>` in the task list here,
where `<Space><Space>` sends `<Space>`, and tables can open tables:

```yaml
keymap:
  global:
    <C-a>: null
    <C-b>: {action: open-table, table: leader}
  tasks:
    <Space>: {action: open-table, table: leader}
  leader:
    w: {action: open-table, table: window}
  window:
    l: focus-term
```

A table no binding opens, and an `open-table` with no such table, are
warned of.

Default bindings in `tasks`:

:::commands
- cmd: q, Q
  desc: show-quit
- cmd: j <Down>, k <Up>
  desc: next-task, prev-task
- cmd: h <Left>, l <Right>
  desc: collapse, expand, a group in the task list
- cmd: H, L
  desc: "`fold {op: close, target: '**'}`, `fold {op: open, target: '**'}`: every group"
- cmd: <M-1> ... <M-8>
  desc: "select-task {index: 0} ... 7"
- cmd: s, x, X
  desc: start-task, stop-task, kill-task
- cmd: r, R
  desc: restart-task, force-restart-task
- cmd: a, C, d, e
  desc: show-add-task, show-duplicate-task, show-remove-task, show-edit-task
- cmd: <Space>
  desc: show-task-menu, also on a right click
- cmd: K, J
  desc: move-task-up, move-task-down, beside the tasks of its group
- cmd: y
  desc: copy-task-command
- cmd: p
  desc: show-commands-menu
- cmd: P
  desc: show-runner-select
- cmd: A
  desc: toggle-all-projects
- cmd: U
  desc: show-update, also by clicking the version in the header
- cmd: z
  desc: zoom
- cmd: v
  desc: copy-mode-enter
- cmd: "?"
  desc: toggle-keymap-window
- cmd: <C-c>
  desc: "send-key {key: <C-c>}, to the task"
- cmd: <C-y>, <C-e>
  desc: "scroll-up, scroll-down {n: 3, unit: line}"
- cmd: <C-u>, <C-d>
  desc: "scroll-up, scroll-down {unit: half-screen}"
- cmd: <PageUp>, <PageDown>
  desc: "scroll-up, scroll-down {unit: screen}"
- cmd: <End>
  desc: scroll-to-bottom
:::

In `term_copy`: `<Esc>` copy-mode-leave, `v` copy-mode-end, `c`
copy-mode-copy, `h` `j` `k` `l` or the arrows copy-mode-move, and
the same scroll keys. Other actions: focus-tasks, focus-term, restart-all,
force-restart-all, veto-task, close-current-modal, duplicate-task (a
copy without the dialog), bell, notify (as in |config/user#events|), show-reload
(the config changes), show-save (what to save to `dekit.yaml`),
show-main-menu (the
menu under the `dekit` badge, also by clicking it), detach, quit (stops
the runner without saving, like |cli/runner/stop|),
`{action: show-runner-select, tab: open}` to open a project from any
directory (`tab` is `switch`, `recent`, or `open`), `{action: switch-runner, kind: project, root: /abs/path}` to
show another runner's tasks, toggle-all-projects to show every running
project's (|cli/attach|), and
`{action: command, command: {...}}` to run any command from
|config/hooks|.

`fold` opens, closes, or toggles groups: `{action: fold, op: close}`
closes the selected group, or the one the selected task is in, and
`{action: fold, op: toggle, target: 'apps/*'}` the groups a path or glob
names, as a target does (|start/targets|). `op` is `open`, `close`, or
`toggle`; toggling several closes them unless they are all closed.
