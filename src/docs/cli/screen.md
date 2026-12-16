---
title: dekit screen
cli: dekit screen
order: 6
related: [cli/attach, cli/ls]
---

Prints what a task's terminal shows right now, without attaching. Handy in
a pipe or for an agent. Its colors follow `--color`: in a pipe, or with
`NO_COLOR`, it prints plain text. With `--json` the result is
`{"screen": "..."}`, the screen as ANSI text. The target must match
exactly one task.

:::usage

```sh
dekit screen web
dekit screen web | tail -20
```
