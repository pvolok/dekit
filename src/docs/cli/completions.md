---
title: dekit completions
cli: dekit completions
order: 19
related: [cli, cli/help]
---

Prints a shell completion script for bash, zsh, fish, or PowerShell. The
generated hook delegates back to `dekit` on Tab, completing subcommands,
flags, help topics, known projects, and live task paths, folders, and
`+tags` from the active runner.

:::usage

```sh
# Bash (~/.bashrc)
eval "$(dekit completions bash)"

# Zsh (~/.zshrc)
eval "$(dekit completions zsh)"

# Fish
dekit completions fish > ~/.config/fish/completions/dekit.fish

# PowerShell ($PROFILE)
dekit completions powershell | Out-String | Invoke-Expression
```
