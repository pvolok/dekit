---
title: dekit runner upgrade
cli: dekit runner upgrade
order: 7
related: [cli/runner, cli/update, cli/kernel, config/kernel]
---

Replaces the running runner with another dekit binary without stopping any
task; attached terminals stay attached. The default is the project's
selected kernel (|config/kernel|); `--binary` names one. Not available on
Windows.

`--all` is for after an update or a build: each running runner whose
binary was replaced since it started switches to what is at that path
now, another version or another build of the same one. The others stay as
they are, also one whose binary is gone. |cli/update| ends with it, and
the console's update dialog does the same. On Windows it lists the
runners that need a restart.

:::usage

```sh
dekit runner upgrade
dekit runner upgrade --binary ~/.cargo/bin/dekit
dekit runner upgrade --all
```
