---
title: dekit reload
cli: dekit reload
order: 4
related: [cli/tasks-diff, cli/down, cli/up, config/tasks, config]
---

Brings what changed in `dekit.yaml` into a running project. A runner
reads the config when it starts fresh; after that the tasks are its own
state: a restart, `down` and `up`, and an upgrade bring them back as
they were, edits made in the console included, and take nothing new
from the config. `reload` is how the config gets in.

A task of the config is known by its path there, also when it was moved
here. For each one a reload finds:

- Changed in the config: the task takes what the config says now. What is set on it here stays, until the config says the same.
- New in the config: added idle; `up` starts it if it autostarts.
- Gone from the config: removed, unless it runs or was changed here.
- Removed here: left out, unless you take it back.
- Added here, and the config has a task at its path now: it is the config's from now on, and what was set on it here stays. A duplicate has only its own changes set; the rest it has from the original, and takes from the config now.

A task renamed in the config is one gone and one new, unless it was moved
to that path here: then it is the same one. So is a task that moves to
another file at the same path. A change is taken whole or
left. One left changes nothing, and the next reload offers it again.

Without `--yes` it only shows that list. With it, it takes the changes
it marked to take. A changed definition applies at the task's next
start: restart a running one to use it. In the console, click the `●`
in the task list title or next to the project name to pick changes
one by one and see what was changed here too.

What the tasks have otherwise than the config is in |cli/tasks-diff|.

A config that does not load, or with a dep on no task in it, is refused,
and nothing changes. The values of environment variables are hidden in
`--json` and in the dialog; `--env` and `e` show them.

:::usage

```sh
dekit reload
dekit reload --yes
dekit reload --json
dekit reload --json --env
```
