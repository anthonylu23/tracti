# The terminal UI

```sh
tracti tui
tracti --remote http://desktop:7878 tui     # another machine's `tracti serve`
```

## Views and keys

Use `1`–`8` or `Tab` to switch between Overview, Sessions, Projects, Models,
Machines, Explore, Efficiency and Compute Usage. `r` cycles the range,
`R` syncs now (rescans local logs, pulls peers, polls meters), `?` lists
every key and `q` quits.

The local TUI [refreshes model prices](usage.md#price-coverage) hourly
in the background. Remote views use the server's prices.

The TUI checks GitHub at launch, every six hours and after sleep. The
installed CLI determines the channel. Stable builds check published
releases and Development builds check the preview feed. If the header
shows `U update`, press `U` to see details. On a [supported CLI
installation](install.md#upgrade), `Enter` downloads and verifies the CLI,
then restarts the TUI with the same arguments. This updates only the CLI.
Press `q` in the panel to quit and print the download link and install
instructions. Development shows the matching CI archive and checksum file.
Press `Esc` to return or `d` to hide that version until next launch.
[Update checks](privacy.md#update-checks) work the same with `--remote`.

Data syncs on a timer (every 30 seconds), on `R` and when a peer brings
rows. Every view is preloaded after each sync, so switching views shows
its data at once and never syncs.
Peers come from `[[peers]]` in the config file, read again before each
pull, so peers added by hand or with `tracti peers add` are pulled without
restarting the TUI ([multi-machine.md](multi-machine.md#adding-machines)).

- **Overview** shows one card per account with a meter per plan window:
  the fill is the share used, then the percentage and the pace
  (`1.5× pace`, yellow above 1.2×; red runs out before the reset). Idle
  windows (not started) are left out, and a card with only idle windows
  reads `idle`; a `reset early` line counts the windows reset ahead of
  schedule in range (`weekly ×3`). Usage without meters (Antigravity) gets
  a one-line card with its cost. Then usage by provider (sessions, tokens,
  share, cost) beside daily tokens stacked by provider in its color: hover
  a column, or walk them with `←`/`→`, to read that day. Then the share of
  cost by project, machine (each with misc, the estimated use outside local
  logs, as its own row) and model, and the latest sessions when there is
  room.
- **Sessions** is a tree (account → project → session → subagents, with
  allocations) or, with `v`, a flat list of every session with details on
  `Enter`.
- **Models** lists each model's share of cost, requests, cache hit and
  usage, with the provider it ran through (`via`). A model used through
  several providers (a Claude model in Claude Code and Antigravity) gets a
  line per provider below it, and `Enter` explores the line by project.
- **Machines** (`5`) lists each machine's version, sync status and usage,
  followed by accounts and plan history.
- **Compute Usage** (`8`) shows each machine's CPU use
  (with the last hour as a sparkline) and temperature, load, memory, swap,
  the GPU's use, memory and temperature (another GPU gets a row of its
  own), disk and uptime; yellow from 85 % (or 85 °C), red from 95. This
  machine is sampled every 5 seconds, peers when they are pulled (every 30
  seconds), so a peer is as current as its `seen` column; the section
  reloads every 10 seconds while shown. A machine whose `tracti` is older
  than this feature is listed as reporting nothing.
- **Explore** shows its filters as a path (`⌫` goes up); `←`/`→` and
  `space` pick what to group by, and `/` filters by a value of the
  highlighted dimension, picked from a list.

The detailed usage tables end their rows with the same
`sessions  tokens  cost` columns. A directory outside any git repository
is its own project, shown as its path and muted (a long path keeps its
end: `~/…/RDS/HW3`). Session lists read last, provider, project, machine,
title, cost; provider and machine show when the list has more than one.

Colors are the terminal's own. Mouse capture is on for the chart: select
text with shift-drag.

## Editing allocations

Allocations are edited in the **Sessions** tree. The selected node's own
allocations (window, limit, used, state) show below the tree.

- `a` opens a form on the node: `Tab` or `←`/`→` picks the window (an
  existing allocation's, else weekly), and the limit is typed as `$50`,
  `50` (USD) or `20%` (plan percent, `five_hour` and `weekly` only).
  `Enter` saves and `Esc` cancels. Changing the amount preserves any note.
  For Antigravity, the compact limit display names the most urgent quota
  pool. `tracti check <node>` lists the results for each pool.
- `x` deletes one of the node's allocations after a `y`/`n` prompt (with
  several, pick the window first).
- If a refresh changes the saved limit or hides the selected target,
  `Esc` discards the stale draft or confirmation. Reopen it on the
  intended node to edit the current value.

Edits go through the API, so they work with `tracti --remote URL tui` too.
See [usage.md](usage.md#plans-forecasts-misc-and-allocations) for what
allocations measure.
