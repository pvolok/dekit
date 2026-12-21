---
title: dekit view list
cli: dekit view list
order: 2
related: [cli/view, cli/view/switch]
---

Lists the views of a runner and the task each shows, or `(removed)` for
one whose task was removed. `--json` prints
`{"views": [{"name", "task": {"id", "path"}}]}`, `task` left out for a
removed one.

:::usage
