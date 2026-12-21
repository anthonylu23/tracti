# tracti documentation

## Using tracti

- [install.md](install.md): building from source, the desktop app, upgrading and uninstalling
- [usage.md](usage.md): the CLI, node ids, plans, forecasts, allocations, tags, checking limits from other tools
- [jobs.md](jobs.md) for local CPU jobs on Linux
- [tui.md](tui.md): the terminal UI's views and keys, editing allocations
- [desktop.md](desktop.md): the desktop app: running it, refresh, settings, keys
- [multi-machine.md](multi-machine.md): peers over SSH, an export-only key, `tracti serve` and `--remote`
- [agents.md](agents.md): the `tracti` skill for agents, and session-start hooks with `TRACTI_TAG`
- [configuration.md](configuration.md): the config file, `[[rules]]`, data locations, environment variables
- [config.example.toml](config.example.toml): a complete, commented config file
- [privacy.md](privacy.md): what is stored and never stored, plan-usage polling and how to turn it off

## Developing tracti

- [dev/architecture.md](dev/architecture.md): architecture, the API, attribution, design decisions
- [dev/jobs.md](dev/jobs.md) for the queue, scheduler and worker protocol
- [dev/data-sources.md](dev/data-sources.md): what each tool writes, and how it is parsed
- [dev/ui.md](dev/ui.md): the design of the TUI and desktop views
- [dev/desktop.md](dev/desktop.md): the desktop app's internals: layout, snapshots, updating Rune
- [../CONTRIBUTING.md](../CONTRIBUTING.md): building, testing and sending changes
- [../AGENTS.md](../AGENTS.md): rules for coding agents (and humans) working on the repo
