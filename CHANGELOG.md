## Unreleased

- Update dekit from the console: press `U` or click the version in the
  header. It installs the latest release, switches the running runners to
  it live, and reopens the console
- `dekit update` and `dekit runner upgrade --all` switch every runner whose
  dekit file has changed, even if the version is the same
- `dekit down <path>` stops a runner whose folder was deleted
- Linux: script tasks still start after the runner's dekit file was
  replaced
- dekit refuses to use a `/tmp/dekit-<uid>` folder that belongs to another
  user

## 0.12.1 - 2026-12-22

- GitHub releases and canary builds now include a static Linux ARMv7
  binary, also available through the shell installer (#261).
- The task dialog edits a text field in your editor (`$VISUAL`, else
  `$EDITOR`, else `vi`), run inside the dialog, with `<M-e>` or
  `<C-x><C-e>`: long commands get room, and what comes back is one line
  (#262)
- Text fields keep their horizontal scroll as the cursor moves across
  them, scrolling left only at the left edge and right only at the right
  edge, and mouse clicks land at the scrolled column (#262)
- `dekit attach <task> --name <name>` attaches the terminal as a view, and
  `dekit view switch <task> --name <name>` shows another task in it from
  elsewhere, without the terminal closing or flickering; `dekit view list`
  shows the views and their tasks, and `dekit view detach` ends one. On
  the wire: `attach` takes `name`, and the methods `view_switch`,
  `view_detach` and `views` (#263)
- A view, or a terminal attached with `--stay`, stays attached when its
  task is removed: it keeps the last screen with a line saying so, until
  it is switched or `q` leaves it (#263)
- `dekit completions <shell>` prints a completion script for bash, zsh,
  fish, or PowerShell. It completes commands, flags, help topics and known
  projects, and the running project's task paths, folders and `+tags`
- A mistyped command, task or tag gets a "did you mean" hint
- `--color auto|always|never` sets when CLI output is colored. `dekit
  screen` follows it, so in a pipe it now prints plain text;
  `--color=always` keeps the colors
- `--json` covers `dekit runner start`, `dekit runner clean` and the
  `dekit kernel` commands, and prints errors as JSON on stderr, with
  `error`, `code` and `hints`. `dekit ls` aligns its columns with spaces
  instead of tabs
- Kitty graphics: animations, relative placements, and image numbers
  work in a task's terminal. An image whose program picked an id of 2^31
  or more is no longer dropped as if it had none
- `dekit up` no longer hangs at times while it starts the runner
- Tasks no longer run with `SIGPIPE` ignored, so `yes | head` ends without
  a broken pipe error
- mprocs: quitting from the console gives each process its time to stop
  gracefully, instead of killing it at once

## 0.12.0 - 2026-12-15

- Windows: a task's program is found on the task's own PATH, with
  `add_path` and the `PATHEXT` extensions, so `npm` and other `.cmd` and
  `.bat` programs start without `cmd /c`; a path such as `./bin/x.exe`
  is from the task's `cwd` (#174)
- Windows: `SIGINT` and `SIGTERM` stop a task in a terminal with a
  Ctrl-C (#90, #104); a batch file's `cmd` does not wait at "Terminate
  batch job (Y/N)?"
- Windows: a program can leave its task's job, and outlive a kill, with
  `CREATE_BREAKAWAY_FROM_JOB`
- A kill, after the stop timeout or from `dekit kill`, takes the task's
  whole process group even with `stop: {group: false}`, which is now
  about the stop signal alone
- Windows: tasks under a runner see Ctrl-C again, typed or sent by
  `stop: {keys: ["<C-c>"]}`
- Windows: empty arguments, and arguments with `"` or a trailing `\`,
  reach the program as written
- What you change in the console stays in the runner, over what the config
  says. "Save to dekit.yaml" in the menus, or the `show-save` action,
  writes to the file the tasks you added, removed, moved, or reordered,
  and changed settings where the file has them as plain values. It
  replaces the `show-write-back` and `save-to-config` actions
- `dekit tasks-diff` shows how the tasks differ from the config, and
  with `--agent` prints it for an agent that edits the files. The console
  counts the tasks changed here in its header, and lists them with the
  changes in the config
- `dekit tasks-dump [target]` prints the tasks as they are now, as a
  config
- `dekit reload` keeps what you set on a task and takes the rest from the
  config, with no conflicts to resolve
- `env` combines key by key with `defaults` (`NAME: null` unsets a
  variable, `env: null` clears all from `defaults`), and `null` on any
  task setting clears what `defaults` set
- Environment variable values are hidden in the console and CLI (`ls`,
  `reload`, `tasks-diff`, `tasks-dump`) unless asked for (`--env`, or
  `<Space>` / `e` in the console)
- `std.env.get(name)` in `!js` config expressions reads the runner's
  environment
- The `update` command, as in a hook, takes `changes`, the keys to set
  over what the config says, instead of `spec`, the whole entry
- Tasks and edits saved by an older version are not read: the first
  `dekit up` after updating starts from the config. A runner still running
  an older version can't be upgraded in place; restart it with `dekit
  down` and `dekit up`
- Letting go of a mouse drag in a task's terminal copies the selection
  (#258); after any copy, `copied N chars to clipboard` shows for a moment
  where the COPY badge was
- The console marks a task that failed, rang the bell, or sent a
  notification, and passes bells and notifications on to your terminal, as
  `dekit attach` does. Progress a task reports shows in the console and in
  `dekit ls`
- `tui.on` in the user config runs console actions when a task exits,
  rings the bell, or sends a notification
- The task dialog scrolls without a collapsible section, and text inputs
  support `Alt`/`Option` word movement and deletion
- `dekit runner stop` and `dekit down` now wait through brief stalls
  past two seconds, so the runner can stop its tasks gracefully and
  `dekit down` can save them (#259)
- RPC: `defaults`, `tasks_diff`, and `tasks_save` methods in place of
  `write_back`; `update` and `duplicate` take `changes`; `changes`,
  `base`, `progress`, `run`, and `last` in task-info; `task-start`,
  `task-ready`, `task-exit`, `task-bell`, `task-notify`, and
  `task-progress` watch events; `notify` attach event

## 0.11.0 - 2026-12-03

- `DEKIT_DATA_DIR` names dekit's data directory on every system, in
  place of the one under `XDG_DATA_HOME` or `LOCALAPPDATA`. On Windows
  the runners' records move with it, so a service running as SYSTEM can
  keep them where an administrator finds them
- `std.process.exec(cmd, args, {cwd, env})`: run the program in another
  directory, and set or (with `null`) remove environment variables for it
- `pty: false` runs a task on pipes instead of a terminal: its log
  holds exactly the bytes it wrote. On Windows a terminal task's log is
  ConPTY's redrawn screen, cursor movements and all
- `user: <name>` runs a task as that user on Unix, with its groups and
  `HOME`, `USER`, `LOGNAME`, `SHELL`; the runner must run as root
- `session: user | admin` runs a task on the desktop of the user signed
  in at a Windows console, with their standard or administrator token;
  the runner must run as SYSTEM
- Windows: every task runs in a job object, so stopping it also stops
  the processes it started
- Windows: a runner started by a command whose output is being read
  (`std.process.exec`, a captured `dekit up`) no longer holds that pipe,
  which kept the reader waiting forever
- The console now runs in `dekit` rather than as a task in the
  runner; an older runner needs `dekit runner upgrade` before the
  console can show it
- The console shows a service as `STARTING` until its ready check
  passes, and a task winding down as `STOPPING`, instead of `UP` (#253)
- A group's count in the console takes the tasks that are ready:
  services up and jobs done, so a group of finished jobs reads `2/2`.
  A running job shows as `RUNNING`, a task waiting to restart after a
  clean exit as `RESTARTING`, and a group turns yellow while a task in
  it is on its way. A service that exited with 0 shows as `DOWN`, not
  `DOWN (0)` (#257)
- The console shows a task killed by a signal as `DOWN (signal 9)` or
  `FAILED (signal 9)`, and one that could not run at all as `FAILED`,
  instead of `DOWN`; either counts as failed in its group
- The console shows a started task that waits for its deps to get ready
  as `WAITING`, instead of `DOWN`, and as `BLOCKED` when a dep won't get
  ready by itself, which counts as failed in its group; `dekit ls` shows
  it as `idle (waiting on deps)` or
  `idle (blocked by deps)`. A task's state has `wanted: true` when it is
  started or a started task needs it, and `live: true` while dekit will
  run it without anyone acting (#256)
- A task keeps its deps up only while its run goes on: once a job is
  done, or a task exits and won't be restarted, its deps stop unless
  something else needs them, and a task that needs the done job no
  longer waits on them. List a dep on every task that uses it
- `projects:` in the user config lists your projects: roots, and
  `~/projects/*` for every dir in a folder. The console's `switch` tab (`<P>`)
  shows them, running or not
- `dekit project list` shows what the list comes to
- `toggle-all-projects`, in the console's commands menu, shows the
  tasks of every running project, each under a row of its own; again,
  it goes back to one project. It has no default key
- `dekit logs [TARGET...]` prints merged task logs with `-f`, `-n`,
  `--since`, `--no-prefix`, and `--json`
- A key binding can be several keys typed one after another, written as
  in vim: `gg`, `<C-w>v`
- `keymap.global` holds bindings for every focus, over the focus's own
- `keymap.<name>` is a table of bindings that `open-table` opens for
  the next binding, from any key; `send-opener` sends the keys that
  opened it, and `<opener>` binds them. By default `<C-a>` in
  `keymap.global` now opens `leader` instead of toggling focus directly:
  `<C-a><Tab>` toggles the focus, and `<C-a><C-a>` sends `<C-a>` to the
  task. User configs that previously unbound or rebound `<C-a>` in
  `tasks`, `term`, or `term_copy` should unbind or rebind it in
  `keymap.global`
- `scroll-to-bottom`, bound to `<End>`, jumps back to the bottom of the
  task screen or copy-mode snapshot
- Key bindings work on non-Latin layouts: a key that types no ASCII
  character counts as the US key in its place, when the terminal
  reports it
- Restore the terminal's own cursor style at exit instead of leaving
  xterm/rxvt with a blinking block (#254)
- Fix the console opening on a collapsed folder instead of the first
  row (#255). It opens on the first row, a folder or a task, and leaves
  a collapsed folder collapsed
- RPC: `watch`, `write_back`, and `logs` methods; `reload` `plan`; the
  `screen-state` event, `scroll-to-bottom` screen command, and
  `cursor_reset` in terminal capabilities

## 0.10.3 - 2026-10-25

- A value tagged `!js` in `dekit.yaml` or a fragment is a JavaScript
  expression, computed when the config loads, as in
  `FIXTURES: !js std.path.join(ctx.dir, "fixtures")`; `ctx` has the
  file's `dir`, the `runner`, and the `vars`
- `vars:` in `dekit.yaml` names values that `!js` reads as `ctx.vars`, in
  order
- `dekit wait <target>` waits until tasks are ready, or with `--for exit`
  until they have exited, and exits 0, 1 for a failure, or 124 when
  `--timeout` runs out; `--timeout 0` checks once
- `--wait` on `up`, `start`, and `restart` returns once what they started
  is ready, and on `stop`, `kill`, and `veto` once it is down;
  `--wait-timeout` bounds it. A failure names the task at the root and
  shows the end of its screen
- `std.dekit.wait(target, {for, timeoutMs})` waits from a script
- `dekit run x --dep db` waits for `db` when it is not ready yet, instead
  of exiting 1 at once
- A running job shows as `running`, not `ready`; `ls --json` and `why`
  carry `kind`
- A stop dekit gave up on, because the process outlived a kill, shows as
  `idle (stop timed out)`, with `reason: "kill_timeout"`
- RPC: the `wait` method and feature, `kind` in task-info, and the
  `kill_timeout` reason
- A `tasks:` key that ends in `/` is a folder: `apps/: {collapsed: true}`
  lists the `apps` folder collapsed at first, and a folder stays while it
  is empty
- `dekit rm apps` removes a folder or a group with everything in it
- The console keeps which groups are collapsed across restarts; `H` and
  `L` collapse and expand every group, and the `fold` action opens,
  closes, or toggles the groups a path or glob names
- `ready: {sd_notify: true}` counts a task ready when it sends `READY=1`
  to the socket `NOTIFY_SOCKET` names, as it would to systemd
- `dekit reload` brings what changed in `dekit.yaml` into a running
  project; the console's header says when the file changed and opens the
  reload dialog
- A runner restart, `down` and `up`, and a live upgrade bring every task
  back as it was; `dekit.yaml` is read at a fresh start and by `reload`
- The console adds, edits, duplicates, moves, and removes tasks: `a`,
  `e`, `C`, `J`/`K` or dragging a row, and `d`; `Space` or a right click
  opens a task's menu, `y` copies its command
- Changes made in the console are written back to `dekit.yaml` in place,
  keeping its comments; what can't be edited safely goes to a coding
  agent (`agent: {cmd: [...]}` in the user config) or is copied as a
  prompt
- Tasks are listed in the runner's order: a task moved in the console
  stays where it was put, across restarts too
- `dekit rm +dynamic` removes every task not from `dekit.yaml`; a
  `dynamic` tag written in the config is refused
- `dekit spawn --cwd` is relative to where the command is typed
- The terminal emulator and renderer were rewritten: true color,
  underline styles and colors, hyperlinks, the kitty keyboard and
  graphics protocols, sixel, and output shaped to what the attached
  terminal can show
- Keymap: `e` opens the edit dialog (`show-rename-task` still works) and
  `C` the duplicate dialog; `duplicate-task` copies without a dialog
- RPC: `reload`; the `update`, `move`, and `set-origin` commands; `add`
  takes the task entry under `spec`; `duplicate` takes `path` and
  `start`; the `changed` and `bad_config` error codes; terminal
  capabilities and the cell size on `attach`, and input as `key`,
  `mouse`, `paste`, `focus`, and `resize` events
- The console follows the terminal's light or dark background;
  `tui.theme: dark | light` in the user config pins it

## 0.10.2 - 2026-10-11

- Add TUI header with menu
- Add screen sweep effect after upgrade
- Drag-scroll in copy mode
- The quit menu: `x` quit, `s` save and quit, `d` detach, `r` switch
  project

## 0.10.1 - 2026-10-08

- Install from npm (`npm install -g @dekit/cli`) or PyPI
  (`pip install dekit-cli`)
- The console groups tasks by path: `web/api` and `web/ui` sit under a
  `web/` group that collapses and expands with `<h>` and `<l>`
- `dekit ls` and the console list tasks in the order of `dekit.yaml`
- `q` in the console asks how to quit: `q` down, `x` quit without saving,
  `d` detach
- `dekit` with no command starts the runner like `dekit up` when it is not
  running
- A binary started as `mprocs` (through a link) runs `dekit mprocs`
- `dekit update` updates only a dekit from the install script; for other
  installs it says to update that way

## 0.10.0 - 2026-09-28

First release of dekit, the next version of mprocs under a new name. It
keeps the mprocs terminal UI and adds a runner that keeps tasks running
after you close the terminal, a CLI to control them, dependencies and
ready checks in `dekit.yaml`, and built-in JavaScript. Existing
`mprocs.yaml` files still run with `dekit mprocs`.

## 0.9.6 - 2026-06-06

- Fix TUI freeze for unserializable keys (#226)

## 0.9.5 - 2026-06-01

- Fix unbounded memory growth when process output contains an unterminated
  terminal control sequence (#225)

## 0.9.4 - 2026-05-30

- Fixed panic when terminal reports zero screen size

## 0.9.3 - 2026-05-20

- Add `{cmd: <shell>}` value for `stop` to run a shell command as the stop
  action (useful for tools like `podman compose` that don't respond to
  signals reliably)
- Fix client hang under terminal backpressure by using async stdout writes
- Fix server panic when a client disconnects during render
- Fix arrow key double-fire on Windows Terminal Preview (#215)
- Less noicy logs, mprocs.log is only created on "error" level logs
- Show never-started procs in gray instead of red (#212)

## 0.9.2 - 2026-03-21

- Fixed Cyrillic input

## 0.9.1 - 2026-03-20

- Fixed double key event with kitty protocol

## 0.9.0 - 2026-03-19

- Add `proc_log` and `procs.*.log` configuration in mprocs.yaml and `--log-dir`
  cli arg
- Add `--on-init` cli arg (#205)
- Add quit-on-finish option (#188)
- Add Procfile support (#192)
- Implement OSC 0-2 (window title)
- A lot of terminal/pty related internals were rewritten

## 0.8.3 - 2026-01-21

- Fix CSI-u input parsing on Ghostty

## 0.8.2 - 2025-12-22

- Fix --cmd send-key when sending Space
- Fix unit tests

## 0.8.1 - 2025-12-20

- Fix #183
- Fix #184

## 0.8.0 - 2025-12-18

- Rewrite terminal input handling. This should fix all known bugs related to key
  handling.
- Add restart-all and force-restart-all commands
- Use pwsh.exe for shell commands (instead of cmd.exe)
- Fix missing resize event when toggling zoom mode
- Properly handles lines wrappings during screen resize

## 0.7.3 - 2025-05-21

- Add --just argument to load recipes from justfile
- Add title configuration for the proc list pane
- Add name optional argument to "add-proc"
- Fix nushell (Handle CPR sequence)

## 0.7.2 - 2025-01-20

- Add duplicate selected process command
- Use blue color for "DOWN (0)"
- Auto-restart only when exit code is not zero
- Add key binding for toggling keymap

## 0.7.1 - 2024-06-29

- Not using upx anymore
- Disable xterm modifyOtherKeys in iTerm2

## 0.7.0 - 2024-06-24

- Terminal sequences parser rewritten using termwiz vt parser
- Copying fixes for Wayland (#88)
- Support cursor shapes
- Various fixes for keyboard handling
- Accept configs with `.json` extension
- Introduce commands menu (press `p`)
- Add autorestart proccess config option
- Add scrollback config option

## 0.6.4 - 2023-02-17

- Add command for renaming the currently selected process (default: `e`)

## 0.6.3 - 2022-08-20

- Reimplement copying.

## 0.6.2 - 2022-08-09

- Fix global mprocs.yaml path when XDG_CONFIG_HOME env var is defined

## 0.6.1 - 2022-07-22

- Add copy mode
- Add `procs_list_width` to settings
- Add mouse scroll config
- Add quit confirmation dialog

## 0.6.0 - 2022-07-04

- Add `hide_keymap_window` to settings
- Add `--npm` argument
- Add `add_path` to proc config
- Highlight changed unselected processes
- Keymap help now uses actual keys (respecting config)
- Clears the terminal before the first render.

## 0.5.0 - 2022-06-20

- Add command for scrolling by N lines (`C-e`/`C-y`)
- Add mouse support
- Add autostart field to the process config

## 0.4.1 - 2022-06-17

- Zoom mode
- Support batching commands
- Allow passing `null` to clear key bindings

## 0.4.0 - 2022-06-08

- Add _--names_ cli argument
- Add stop field to the process config
- Add cwd field to the process config
- Add key bindings for selecting procs by index (`M-1` - `M-8`)
- Add keymap settings

## 0.3.0 - 2022-05-30

- Add "Remove process"
- Change default config path to mprocs.yaml
- Parse config file as yaml

## 0.2.3 - 2022-05-28

- Add "Add process" feature
- Use only indexed colors

## 0.2.2 - 2022-05-22

- Add experimental remote control
- Add $select operator in config
- Add restart command
- Add new arrow and page keybindings
- Fix build on rust stable

## 0.2.1 - 2022-05-15

- Fix terminal size on Windows

## 0.2.0 - 2022-05-15

- Scrolling terminal with <C-u>/<C-d>
- Environment variables per process in config
- Set commands via cli args

## 0.1.0 - 2022-04-05

- Full rewrite in Rust. Now compiles well on Windows
