---
title: dekit view switch
cli: dekit view switch
order: 1
related: [cli/view, cli/attach]
---

Shows a task's screen in the view attached with `--name`, in place of
what it shows. The target is resolved as for |cli/attach| and must name
one task with a screen; its runner is the one the view is looked for on.

:::usage

```sh
dekit attach web --name editor     # in the terminal to drive
dekit view switch api --name editor
```
