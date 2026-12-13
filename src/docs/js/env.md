---
title: std.env
summary: Read environment variables.
related: [js, js/process, config/js]
order: 40
---

:::fields kind=js
- key: std.env.get
  signature: "(key: string) => string | undefined"
  desc: The value of an environment variable, or `undefined` when unset.
:::

In a `!js` config expression, `std.env.get` reads the runner's
environment (|config/js|). In a script task, it reads the task's
environment, which also includes `DEKIT_RUNNER_ROOT` and
`DEKIT_RUNNER_KIND` (|start/runners|).
