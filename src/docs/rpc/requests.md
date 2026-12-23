---
title: Requests
summary: The request methods, their params and results, and the error codes.
related: [rpc, rpc/attach, start/targets]
hidden: true
order: 10
---

A connection carries any number of requests, and several may be in flight
at once. `id` is chosen by the client, unique per connection, and
correlates each response; responses may arrive out of order. `attach`,
`wait`, `watch`, and `logs` with `follow` are the exception: each takes
over the connection, as its own section says. Empty params
are omitted on the wire; receivers treat missing, `null`, and `{}` params
the same.

:::commands
- cmd: command
  desc: "Params are a command verbatim (`{command: start, target: ...}`); result `{matched}` for task-directed verbs, `add`, and `up`; `{stop_within_ms}` for `down` and `quit`; `{}` for `batch`."
- cmd: ls
  desc: "Params `{target?}`, default `**`; result `{tasks: [task-info]}`."
- cmd: watch
  desc: "Params `{target?}` as for `ls`; result `{}`, then the connection is a watch session (|rpc/requests#watches|). Feature `watch`."
- cmd: why
  desc: "Params `{target}` for one task; result the why object: its state, `wanted` and `live` (when set), `supported`, `vetoed`, `pinned`, `saved_pin` (when set), `required_by`, `deps`, `attempts`."
- cmd: screen
  desc: "Params `{target}` for one task; result `{screen}` as ANSI text."
- cmd: attach
  desc: "Params `{target, width, height, cell_width?, cell_height?, until_exit?, caps?, name?, stay?}`; result `{}`, then the connection is in session mode (|rpc/attach|). A `name` another session has is `name_taken`; `name` and `stay` need feature `views`."
- cmd: view_switch
  desc: "Params `{name, target}`: the view `name`, an attach session with that name, shows `target` from now on (|rpc/attach#views|); result `{}`, sent ahead of the paint. No view by that name is `no_match`, and `busy` while an upgrade is under way; the target is resolved as for `attach`. Feature `views`."
- cmd: view_detach
  desc: "Params `{name}`: ends the view `name` with `bye` (`quit`); result `{}`. No view by that name is `no_match`, and `busy` while an upgrade is under way. Feature `views`."
- cmd: views
  desc: "No params; result `{views}`: the views by name, each `{name, task?: {id, path}}`, `task` absent once a `stay` session's task was removed. Feature `views`."
- cmd: reload
  desc: "Params `{apply?, plan?}`; result `{plan: {changes, order?}, applied, errors}`: what dekit.yaml would change (|cli/reload|), carried out with `apply`. A change is `{kind, path, apply, fields?, reason?, failed?}`, a field `{key, was, config, kept?}`: what the config said and says now, and `kept` when the task has something else set on it, which stays. `reason`, why it is off unless asked, is `removed-here`, `changed-here`, `running`, or `{in-the-way: <path>}`. `plan`, a plan a reload answered with its changes' `apply` set as wanted, is what the plan made now takes of each change it lists, by kind and path; the others are left. The config on disk not loading is `bad_config`, and so is one by which, with what is changed here, a task would wait for itself: nothing is changed then."
- cmd: tasks_diff
  desc: "No params; result `{tasks}`: how the tasks differ from the config as last loaded (|cli/tasks-diff|), each `{kind, path, file?, at?, keys?}`, a key `{key, config?, here?}`. The values of environment variables are in it: a client hides them."
- cmd: tasks_save
  desc: "Params `{plan?}`; result `{plan: {items}, saved, errors}`: the tasks added, removed, moved, and changed here, and their order, to write to dekit.yaml (|start/runners#saving|). An item is `{kind, path, to?, keys?, env?, apply, why?}`: `kind` is `added`, `removed`, `moved`, `changed`, or `order`; `keys` names the settings changed; `env` names the variables whose values would be in the file; `why` says why it can't be saved. `plan`, a plan answered before with its items' `apply` set as wanted, writes those and takes the file in, with what failed then in `errors`. `unsupported` says why nothing was written."
- cmd: upgrade
  desc: "Params `{binary}`; result `{version}` from the new binary once it has taken over."
- cmd: defaults
  desc: "No params; result `{defaults}`: what a task added now has where its entry says nothing, as an entry."
- cmd: wait
  desc: "Params `{target?, command?, for?, timeout_ms?}`; result `{}`, or `{matched}` for a command, then the connection is a wait session (|rpc/requests#waits|). Feature `wait`."
- cmd: logs
  desc: "Params `{targets?, follow?, lines?, since_ms?, after_seq?}`, default every task (`**`); result `{tasks, records, more?}`, then with `follow` the connection carries new records (|rpc/requests#logs|). Feature `logs`."
:::

A target is written as on the command line (|start/targets|): a path, a
glob, or a `+tag`, optionally in a space. The exact runtime-id form is the
object `{"id": 7}`. A runner qualifier is resolved by the client and never
sent to a kernel; a malformed target is `bad_target`.

## Commands

Every mutation is one `command` request whose params are the command
itself: a `command` tag plus its fields. Task-directed verbs (`start`,
`stop`, `kill`, `veto`, `restart`, `force-restart`, `remove`, `rename`,
`duplicate`) carry a `target`, act on the matches atomically in the kernel, and reply with `{matched}`, the count of tasks
acted on; `remove` counts the folders it takes too. A task registered
concurrently
is either fully included or fully excluded. Zero matches is a normal
reply, not an error.

`add {target, spec, place?, start?}` registers a
process task at an exact path, listed by `place` as for `move` (last
unless it says), and starts it unless `start` is `false`. `spec` is its
entry, with any key a task takes in |config/tasks|: `cmd` is an argv run
without a shell (a string is split into one as in
|config/tasks#commands|), and an empty one is `invalid_params`; `script`
is a `.js` or `.mjs` file to run instead (|js|). `env` values of `null`
unset a variable, each of `deps` is a task's exact path (`@space/path`
in another space): a pattern or a tag is `bad_target`, and one that is
not there is `no_match`; one that waits for a task at this path, itself or
through its deps, is `invalid_params`. A taken path, or one above or under another
task, is `path_taken`. The task takes the project's `defaults` for what
the entry leaves out, except `autorestart`, which is then `never`.

`update {target, changes, was?, restart?}` changes the task at an exact path
in place, from its next start, or at once with `restart`. A task has what
its config entry and `defaults` say, its base, and over that what was set
on it in the runner: `changes` is all of that, in place of what was set
before. It has the keys of an entry, none of them required:

- a key with a value sets it, whatever the base says by then
- `null`, or an empty list for `deps` and `tags`, sets it to none
- a key left out is the base's again

`env` sets each variable by itself: one left out is the base's, and `null`
unsets it. The parts of `stop` and `log` also combine independently. A whole
`null` clears every part, and for `env` every variable the base sets. With `was`, the update is refused (`changed`)
when what is set on the task is no longer that. A task without a
definition is `bad_target`. Deps the task did not have are checked as for
`add`.

`duplicate {target, name?, path?, changes?, start?}` copies each match, with
its deps and tags, right after it, labeled `name` if given. With `path`
or `changes` the target is one task: the copy goes to `path`, and has `changes`
set on it, as for `update`, instead of what the task has set; `changes`
takes no `name` beside it. A fixed log file stays with
the original unless `changes` explicitly sets the copy's file. The copy is a
task of its own: it has the original's base, and nothing done to the
original later changes it.

`move {target, to?, place?}` moves a task, or a group with every task in
it, to `to`, listed by `place`: `keep`, `first`, `last`, or
`{after: path}`. A taken path is `path_taken`. The deps on a task that
moves follow it; a move after which a task would wait for itself is
`invalid_params`.

`up` takes no target. It pins and starts the tasks that were started when
the tasks were last saved (their saved pin, which it clears) and the
tasks tagged `autostart`, with their dependencies, and replies
`{matched}` with how many that was. It leaves running tasks and done
jobs alone, so it is safe to repeat.

`down` saves the tasks for the next `up` and stops the runner; `quit`
stops it without saving. Both reply `{stop_within_ms}`: how long
its stops can take at most, each task's stop timeout and kill along its
deps, plus the save. `batch {commands}` runs a list in order and replies
`{}`.

`why`, `screen`, and `attach` need exactly one task: `no_match` when the
target matches none, `ambiguous` when it matches several, `no_screen` when
the task has no screen.

## Task state

`ls` task-info and `why` carry a stable state token: `idle`, `starting`,
`running`, `ready`, `stopping`, `backoff`, `done`, or `exited`. A job is
`running` until it ends, never `ready`. `done`, `exited`, and `backoff`
also carry how the last run ended: `exit_code` or `signal`, and `reason:
"ready_timeout"` when the task was stopped for not being ready in time,
which a `stopping` task carries too while that stop is under way. An
`idle` task carries `reason: "kill_timeout"` when its last stop was given
up on: the process outlived a hard kill and may still run. `wanted:
true` marks a started task and each task one needs: the kernel runs it
once its deps are ready, so an `idle` one is waiting on them. `live:
true` marks one the kernel will run, or keep running, without anyone
acting (|rpc/requests#waits|); a wanted `idle` task that is not live
waits on a dep that won't get ready by itself. Both are left out when
false. `run` is the number of the task's current or last run, counting
from 1 (absent before the first), and `last` how the last run that
ended did, kept through the runs after it: `{run, exit_code?, signal?,
cause?}`, `cause` being absent when it ended on its own, `stop` when it
was asked to (a stop, kill, restart, or quit, or its deps let go), and
`ready_timeout` when it was stopped for not getting ready in time.
Task-info is `{id, path, label?, kind, state, exit_code?, signal?,
reason?, wanted?, live?, run?, last?, spec?, changes?, base?, origin?}`
where `path` is the space-qualified target of
the task (`@space/path`, or just the path in the default space), `kind`
is `service` or `job`, `spec` all it has as dekit.yaml writes an
entry (absent for a task not made from one), `changes` what was set on it in
the runner and `base` what it has without that (both absent when nothing
was), and `origin` the config entry it is written in,
`{file, key, mount?}` (absent for the runner's own).

## Waits {#waits}

`wait` waits until a set of tasks meets a condition. With `target` it
observes the tasks the target matches when it begins; for `ready`, the
ones nobody wants are left out, unless that leaves none. With `command`,
one of `up`, `start`, `restart`, `force-restart`, `stop`, `kill`, or
`veto`, it carries the command out and waits on the tasks it acted on,
in the same kernel step; `for` is then refused, and any other command is
`invalid_params`. No task to wait on is `no_match`, except after `up`.

`for` is `ready`, the default, or `exit`; the stop verbs wait for down.
Each turns on whether a task is *live*: wanted (started, or needed by a
started task, and not vetoed), its run not ended (`exited`, `done`, or
stopping after a failed start that `autorestart` won't retry), and each
dep satisfied or live itself. A task in `backoff` is live.

- `ready`: met when the task is ready, or done for a job; failed when it is neither that nor live.
- `exit`: met when the task has no process and isn't live; failed if its last run failed, its stop was given up on, or a dep that can't get ready held it back.
- down: met when the task has no process and isn't live, whatever its last run was; failed while it is live, or when its stop was given up on.

`ready` and down fail as soon as one task fails; `exit` waits for every
task first. `timeout_ms`, at most 24h, ends the wait as `timeout`; 0
checks once. The set is fixed when the wait begins, and each step of the kernel is checked
whole: met is every task at once.

Like `attach`, it is the last request on its connection. After the ok
response the server sends `tasks {tasks}`, the set as it is, then
`task-changed {..}` for a task whose state or standing changes and
`task-removed {..}` for one that goes, each a task, and last `wait-done
{wait, tasks, quitting?}`, `wait` being `met`, `failed`, or `timeout`,
and `quitting: true` when the runner is stopping, so that nothing is
wanted; then it closes. Each task is its task-info plus `wait`
(`pending`, `met`, `failed`) and, when it failed, `blocked_by` (the task
at the root of it, when that is a dep) or `removed: true`, and in
`wait-done` its `why` (the `why` object). A wait is carried across a
live upgrade, and the new image sends `tasks` again; a task removed
before it, whose standing was final, is not in that set.

## Watches {#watches}

`watch` is `ls` kept current: it follows the tasks its target selects,
in one space. Like `wait`, it is the last request on its connection:
after the ok response the server sends events until the client hangs up
or the runner quits (`bye` with `quit`); nothing the client sends
changes it.

- `tasks {tasks, folders?}`: the selected tasks as they are, in list order, each its task-info plus `after`, the id of the task or folder listed right before it (absent for the first); with the default `**`, also the folders, each `{id, path, after?, collapsed?}`. It replaces whatever the client knew. It comes first, and again in place of the events a client too far behind missed.
- `task {..task-info, after?}`: a selected task, new or as it is now, listed right after `after`: the client adds it, or updates it and moves it there.
- `folder {id, path, after?, collapsed?}`: a folder, with the default `**`, new or listed elsewhere now; `collapsed` is how a new one starts out.
- `task-removed {id}`: the task or folder is gone.
- `task-start {id, run}`: run `run` of a selected task started.
- `task-ready {id, run}`: it got ready (a job never does).
- `task-exit {id, run, exit_code?, signal?, cause?}`: it ended, as `last` then says.
- `task-bell {id}`: a selected task's terminal signalled (bell or attention request).
- `task-notify {id, title?, body?, urgency?}`: a selected task's terminal sent a desktop notification (`urgency`: `low`, `normal`, or `critical`, omitted when `normal`).
- `task-progress {id, state?, value?}`: a selected task's OSC 9;4 progress indicator changed (`state`: `normal`, `error`, `indeterminate`, or `paused`; `value`: `0..=100`; `state` absent when cleared).
- `config-changed {}`: a file the runner's config is read from changed, or what it last took in of it did (a reload): a dry `reload` may answer otherwise now.

`after` is in the order of the whole list: with a target other than
`**` it can name a task or folder the session never sends, which the
client places nothing after. Whether a target selects a task is settled
when the task comes. A live upgrade ends a watch with `bye` (`upgrade`);
the client watches again, and is sent `tasks` by the new image. The
events come in the order the kernel made them. `task-start`,
`task-ready`, and `task-exit` are told as they happen, each ahead of
the `task` the change settles in; a client that wasn't watching, or
fell behind, is not told them again, and has `run` and `last` instead. A client that stops
reading is sent nothing more until it reads again; one that falls more
than a few MiB behind is sent `tasks` in place of what it missed.

## Logs {#logs}

`logs` reads what tasks logged: the lines dekit took from their output
(|cli/logs|), and when they started and exited. `targets` is a list of
targets, and the tasks are every task any of them matches; none is
`no_match`. The result's `tasks` are their paths, in list order, and
its `records` the last `lines` of what they logged (every one kept, by
default), only those logged within the last `since_ms` if
given, in the order they were logged; without `follow`, the lines the
tasks are writing come last, as `open` records, unless `lines` is 0.
When the records do not fit in one frame, without `follow` the result
sets `more: true` (ask again with `after_seq` set to the last record's
`seq`, and `open` records come on the final page); with `follow`, the
rest of the backlog follows as `logs` events.

A record is `{seq?, time_ms?, task, kind, ...}`: `seq` orders records
across the runner's tasks, `time_ms` is when it was logged (ms since the
Unix epoch), and `task` is the task's path as in task-info. `kind` is
`line {text}`, `open {text}`, `started`, `exited {code?, signal?}`, or
`dropped {count}`; `open` and `dropped` have no `seq` or `time_ms`.

With `follow`, like `wait`, it is the last request on its connection.
After the response, each batch of new records comes as a `logs
{records}` event. The set is matched again as tasks are added, removed,
renamed or retagged: a task that joins shows what it logs from then on.
A client that reads too slowly for a task's log (it keeps 10,000
records) first gets a `dropped` record for it. The session ends with a
bye: `quit` when the runner stops, `upgrade` when it is replaced live.

## Error codes

`unknown_method`, `invalid_params`, `no_match`, `ambiguous`, `bad_target`,
`path_taken`, `changed`, `bad_config`, `no_screen`, `internal`,
`unsupported_protocol`, `unsupported`, `busy`, `name_taken`. Codes are wire API;
messages are human text and may change.
