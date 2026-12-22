<p align="center"><img src="assets/icon-256.png" width="128" alt="tracti: a smiling saguaro at dusk"></p>

# tracti

*A cactus-themed tracker for your agents' usage. 🌵 Like a saguaro, it
stores up every drop (token) and stays put on every machine.*

Usage tracker and allocator for agentic coding tools: Claude Code, Codex and
Antigravity (`agy`), across your machines.

`tracti` reads the logs these tools already write and shows where usage goes:
by machine, project/repository, session, subagent, model and account. Usage
is priced at list API rates (cache reads and writes priced separately) to
give an **API-equivalent cost** that is comparable across providers, next to
the **plan windows** (5-hour / weekly) that actually limit you.
Tracti refreshes list prices hourly from [models.dev](https://models.dev)
and keeps an offline copy, including retired GPT-5 Codex rates. Codex
usage with a matching `vendor/model` ID uses OpenRouter list prices.
Run `tracti pricing` to see input, cache-hit,
cache-write and output rates, their sources and the last successful update.
[Check coverage by model or configure refreshes](docs/usage.md#price-coverage).

Every machine tracks its own usage. Any machine can show all of them by
pulling the others' data over SSH when you look; Tailscale is optional.
Nothing runs in the background.

![The terminal UI's overview: plan windows with pace, usage by provider, daily tokens, and shares by project, machine and model](assets/screenshots/tui.png)

![The desktop app's overview, with the same data](assets/screenshots/desktop.png)

<sub>Screenshots use synthetic demo data.</sub>

## Features

- Codex history includes both live logs and compressed `.jsonl.zst` rollouts.
- **Usage by anything**: provider, account, machine, project, session (with
  subagents rolled in), model, git branch or a tag you set at launch.
- **Plan meters** from the tools' own usage endpoints, with pace forecasts,
  reset tracking (including early resets) and a "misc" estimate of plan
  usage outside your machines. `tracti accounts --history` shows observed
  plan changes. Active limits and forecasts follow the current plan.
  Older Codex readings without a login stay in meter history after an
  identified reading replaces them.
- **Allocations**: optional limits on any node, in API-equivalent dollars or
  plan percent. They warn without blocking work. Antigravity checks Gemini
  and Claude/GPT percentages independently.
- **Several machines** without a server: peers are pulled over SSH on
  demand, incrementally and idempotently.
- **Compute per machine**: CPU, memory, swap, GPUs, temperatures, disk,
  load and uptime of every machine, with the last hour as sparklines
  (`tracti compute` and the **Compute Usage** tab).
- **A terminal UI** (`tracti tui`) and a desktop app, both over the same API.
- **An agent skill**, so Claude Code, Codex and Antigravity can answer
  "how much of my weekly window is left?" by running `tracti`.
- **Metadata only**: prompts, responses and auth tokens are never stored.

## Quick start

Check [GitHub Releases](https://github.com/anthonylu23/tracti/releases)
for Linux and macOS downloads. To build from source you need Rust 1.90 or
newer and a C compiler. See [installation and upgrades](docs/install.md).

Install the [desktop app](docs/install.md#the-desktop-app-optional) once and
pin the installed copy. Source and downloaded upgrades keep the macOS app
directory and Linux launcher path. **Stable** is the default update channel.
[Development](docs/desktop.md#updates) offers opt-in CI builds from `main`.

The desktop app and TUI check for updates on launch, every six
hours and after sleep. Choose **Update and Restart** in desktop Settings
to update the app and a supported local CLI together. You can also enable
automatic updates. In the TUI, press `U` and then `Enter` to update just
the CLI and restart the TUI. See [upgrades](docs/install.md#upgrade) for
supported installations. Set `TRACTI_NO_UPDATE_CHECK=1` to opt out.

```sh
git clone https://github.com/anthonylu23/tracti && cd tracti
cargo install --locked --path crates/tracti
tracti usage            # last 7 days by provider and project
tracti tui              # the terminal UI
tracti jobs nodes       # enrolled workers and reserved capacity (Linux)
tracti jobs list --finished-limit 20
tracti jobs stats --since 7d  # reserved compute by project and node
```

`tracti tree` shows each account's projects and plan usage over the range.
Misc estimates appear beside the measured totals. Antigravity has a
separate misc row for each quota pool.

```
all usage  $1,240  3.10B
├─ claude · Max 20x · 1a2b3c4d  $1,180  2.95B    95%  plan 42% wk
│  ├─ app  $910.40  2.30B    77%
│  ├─ ~/scratch  $190.12  410.2M    16%
│  ├─ website  $61.03  180.5M     5%
│  ├─ … 2 more  $18.45
│  └─ misc  unknown (no calibration)
└─ codex · Plus · 5e6f7a8b  $60.10  150.3M     5%  plan 130% wk over 2 windows
   ├─ app  $41.20  98.1M    69%
   ├─ website  $18.90  52.2M    31%
   └─ misc (est.)  12% (8–17%)  ≈$6.20  medium confidence
```

## Documentation

User guides:

- [Install](docs/install.md): building from source, the desktop app, upgrading
- [Usage](docs/usage.md): the CLI, node ids, plans, forecasts, allocations, tags
- [CPU jobs](docs/jobs.md) use Docker on Linux. The previous transport ran once on a second machine through Tailscale SSH. The pinned TLS listener was reviewed independently and has yet to run on a real second machine.
- [Terminal UI](docs/tui.md): views, keys, editing allocations
- [Desktop app](docs/desktop.md): running it, settings, keys
- [Several machines](docs/multi-machine.md): peers over SSH, `tracti serve`
- [Agents](docs/agents.md): the `tracti` skill and session-start hooks
- [Configuration](docs/configuration.md): the config file, rules, data locations
- [Privacy](docs/privacy.md): what is stored, what is polled, how to turn it off

For contributors, [docs/README.md](docs/README.md) also lists the developer
docs: architecture, data sources, UI design and desktop internals.

## Status and future work

`tracti` is pre-1.0. It runs on Linux and macOS; the CLI, the JSON output
and the database schema may still change.

Planned:

- Developer ID signing and notarization for the macOS app.
- Comparing peer versions with the latest release and offering upgrades.
- A web UI served by `tracti serve`.
- Windows support.

## Contributing

Issues and pull requests are welcome. See
[CONTRIBUTING.md](CONTRIBUTING.md) for how to build, test and propose
changes, and [AGENTS.md](AGENTS.md) for the repository's rules.

## License

MIT. See [LICENSE](LICENSE).
