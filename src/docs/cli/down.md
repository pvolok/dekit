---
title: dekit down
cli: dekit down
order: 3
related: [cli/up, cli/stop, cli/runner/stop, start/targets]
---

The workday end verb. It stops every task and the project's runner, and
saves the tasks, their definitions, their screens, and which ones you
had started. The next start of the runner brings the tasks back idle
with their screens, as they were: a `dekit.yaml` edited meanwhile is
taken by |cli/reload|. |cli/up| starts the ones you had started. Running it when the runner is
not running does nothing.
A runner that crashed or was killed saved nothing, and one stopped with
|cli/runner/stop| saves nothing, so its next start begins from
`dekit.yaml`.

`down` takes a runner, not a target: `host`, `project`, or a path to a
project root (|cli/runner|), which still names a running runner once the
folder itself is deleted. To stop tasks and keep the runner, use
|cli/stop|; `dekit stop '**'` stops all of them. How `stop` differs from
`veto` and `kill` is on |start/targets|.

:::usage

```sh
dekit down
dekit down ~/src/api
dekit down host
```
