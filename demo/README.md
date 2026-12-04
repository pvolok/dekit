# dekit demo

A small made-up web shop, Larkspur, used to take the terminal UI and CLI
screenshots for the README and dekit.run. Every task is a script on
dekit's built-in JavaScript runtime that prints fixed output: nothing
listens on a port, and nothing needs installing besides dekit.

```sh
cd demo
dekit up            # every task has filled its screen within 2 seconds
dekit attach        # the terminal UI, made for 110x30
dekit runner stop   # stop without saving, so the next run starts fresh
```

The tasks are in two folders, `app/` and `utils/`. After `up`: `app/db`,
`app/cache`, `app/api`, `app/worker`, and `app/web` are up, `app/migrate`
and `utils/lint` are done, `utils/test` failed with exit code 1, and
`utils/e2e` is idle (`dekit start utils/e2e` runs it).

The output is the same on every run: fixed times and dates, no randomness.
About 4 seconds after its first screen, each service adds a line every few
seconds so a recording looks alive. For still screenshots, start the
runner with `DEMO_STILL=1 dekit up` and the services stop after their
first screen. `DEMO_SLOW=1` slows the start down, so the console's
`STARTING`, `WAITING`, and `RUNNING` last long enough to see.
`DEMO_FAIL_ONCE=<file>` makes `app/cache` fail at its first start,
leaving `app/api`, `app/worker`, and `app/web` `BLOCKED`; it makes the
file to remember, so `app/cache` comes up when restarted. Remove the file
to fail again.

Your own `~/.config/dekit/config.yaml` also changes the TUI;
`XDG_CONFIG_HOME=/nonexistent dekit up` leaves it out.

## Screenshots

`screenshots.sh` renders the two pictures of the README into `img/` at the
repo root: `dekit-tui.png`, the TUI with `app/api` selected, and
`dekit-up.png`, `dekit up` followed by `dekit ls`. Both are PNGs at twice
the terminal's size, the same bytes on every run. It needs Python 3 and
[freeze](https://github.com/charmbracelet/freeze), and runs the `dekit`
named by `DEKIT` (default: `dekit` on PATH):

```sh
cargo build -p dekit --locked
DEKIT=target/debug/dekit demo/screenshots.sh
```

It starts the demo in still mode without your config or saved tasks,
waits for the tasks to settle, and stops the runner with
`dekit runner stop` at the end, also when it fails. It refuses to run
while a runner for `demo/` is already up.
