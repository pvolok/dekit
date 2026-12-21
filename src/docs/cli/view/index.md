---
title: dekit view
cli: dekit view
order: 15
related: [cli/attach, cli/view/switch]
---

A view is a terminal attached with a name: `dekit attach web --name
editor`. It shows one task and can be driven from elsewhere, such as an
editor that keeps one terminal open and has it show the task you are
working on: `switch` shows another task in it without the terminal
closing or flickering, and `detach` ends it. Names belong to the runner
the view is attached to: `switch` reaches the view through the target's
runner, so the new task must be on the same runner.

A view stays attached when its task is removed, showing its last screen
with a line at the bottom, until it is switched or you press `q`.

:::usage
