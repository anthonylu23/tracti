# UI

The look of tracti's interfaces. The TUI (`crates/tracti-tui/src/ui/`) is its
reference implementation; the desktop app maps the same roles and
components onto a window (see [Desktop](#desktop)), and any other client
should follow them so the clients read as one product. TUI code lives in
`ui/theme.rs` (tokens), `ui/widgets.rs` (components) and one module per
view; what both clients compute (plan cards, shares, formatting) is in
`crates/tracti-view`.

## Principles

1. **Quiet by default.** Every screen answers one question. Numbers carry
   the meaning; text explains only what a number cannot. Explanations go
   to the help (`?`), not the screen.
2. **One accent.** Data marks (bars, meters, the live dot, the active tab)
   use the accent. Yellow and red appear only when something needs
   attention: ahead of pace, near or over an allocation, a peer unreachable.
3. **The user's palette.** Colors are roles mapped onto the host's palette,
   never fixed values. The TUI uses named ANSI colors and modifiers only
   (a test asserts no RGB or 256-color cell is drawn), so it follows the
   terminal's theme, dark or light.
4. **Borderless.** Sections are separated by whitespace and a small
   uppercase label, not boxes or rules. Only overlays (help and update details) get a border.
5. **Built for several accounts.** Plan usage is grouped per account, so a
   second login of a provider adds a card rather than changing the layout.

## Tokens

| Role      | Use                                              | TUI (ANSI)        |
|-----------|--------------------------------------------------|-------------------|
| text      | body text                                        | default fg        |
| muted     | labels, units, times, headers, secondary values  | `DIM`             |
| strong    | the figure a row is about, account names         | `BOLD`            |
| label     | section labels (`PLANS`)                         | `DIM` + `BOLD`, uppercase |
| accent    | bars, meters, live dot, active tab               | cyan              |
| warn      | ahead of pace, near a limit, unreachable peer    | yellow            |
| danger    | runs out before reset, over a limit, errors      | red               |
| selected  | selected row, active chip                        | `REVERSED`        |
| provider  | a provider's series: chart segments, legend dots | claude light red, codex white, antigravity magenta |

Provider colors are series colors, used only next to a provider's name
(the legend dot, its chart segment), so they never read as warnings.
Misc (plan use not in local logs) is an estimate: muted, with a light
`░` bar and `~` on its figures, never a new color.

## Glyphs

| Glyph       | Meaning                                                  |
|-------------|----------------------------------------------------------|
| `●`         | live: active in the last 10 minutes                      |
| `▲`         | needs attention (allocation, unreachable peer, error)    |
| `↻ 2h 10m`  | the window resets in                                     |
| `×3`        | how many times (a window's early resets)                 |
| `·`         | separator between facts on one line                     |
| `━` `─`     | meter fill and track                                     |
| `░`         | an estimated share (misc)                                |
| `›`         | a level of a path (Explore's filters); before typed text |
| `▏…█`       | horizontal bars, eighth-cell precise                     |
| `▁…█`       | column chart, eighth-cell precise                        |
| `~$`, `$*`  | partly estimated cost; some requests unpriced            |

## Components

**Update notice.** A newer release adds `U update` and its tag to the
header. Only pressing `U` opens the details. The desktop uses a sidebar
button above the machine summary, visible across views. It offers Update
and Restart, Update CLI and TUI or Restart Now depending on the selected
packages and installation state. Settings also shows the CLI path, check
status, release link and update preferences. The TUI update panel offers
Enter to install and restart on supported user installations.

**Section label.** `PLANS  aside`: uppercase label, optional muted aside on
the same line. Entity headings (a session, a project) use **title**
instead: the name in strong, not uppercased.

**Meter** (one plan window):

```
weekly ━━━━━━━━━━━━━━━━━━━━━━━━━━━━────  91%  1.5× pace  out Tue 07:23
```

- Fill is the share used, on a light track. Nothing else is drawn on it.
- Pace is text beside the percentage: `1.5× pace` is using the window 1.5×
  as fast as an even pace would; warn above 1.2×, muted otherwise, absent
  when idle, reset or unknown.
- Tone: accent normally, warn when pace > 1.2, danger when the window runs
  out before it resets or is ≥ 90% used, muted when the window has reset
  without a new reading (then `–` and `↻ reset`).
- An idle window (not started: it opens at the next use) is not drawn; a
  card whose windows are all idle says `· idle` (muted) on its title.
  Antigravity's card is the exception: its two groups of models,
  `Gemini 5h`/`weekly` and `Claude/GPT 5h`/`weekly`, are drawn even while
  idle (`0%  not started`).
- Tail: `↻ 2h 10m` (muted) normally; `out Wed 04:44` (danger) when it runs
  out first, `~` when projected from the window average; `full · ↻ 2h`
  when already used up.

The overview shows the previous plan and age of a change for 24 hours.
Machines lists observed plan periods for accounts that changed. The TUI
uses spare rows there. The full history is in `tracti accounts --history`.

**Account card.** Title (config label, else provider) in strong, plan in
muted, a short account id only when a provider has several unlabeled
logins, the account's API-equivalent cost in range right-aligned (muted).
When account metadata lacks a plan, use the most recently observed
forecast with a plan label. The order of windows is for display only.
Then one meter per window: `5h`, `weekly`, then model-scoped limits named
by model (`Fable`). Label, pace and tail columns share widths across all
cards so every meter lines up. Under the meters, when the account had
early (unscheduled) resets in range, one line:

```
reset early  5h ×2 · weekly ×3
```

per window, how many (`×2`, omitted for one); `tracti resets` has the detail.
Usage without a matching meter appears after the metered cards on one line
with its cost, for example `antigravity · no plan meters`.
Cards fill as many columns as fit a usable meter (three at most), each
going to the shortest column so a short card never leaves a hole beside a
tall one. A card is drawn whole or not at all: when the plans do not fit,
the blank lines between cards go first, then the cards that do not fit,
counted on the label (`PLANS  … 1 more`).

**Share panel.** `PROJECTS` and rows of `name  ███████▊  41%  $3,151`:
each row's share of the panel's cost, bar capped at 32 cells so the
figures stay near it; names stay whole while the bar keeps 8 cells; at
most six rows, the rest folded into `… n more`.
Misc, when estimated, is its own last row: muted, `░` bar, `~9%  ~$380`.
Shares are of local cost plus misc, so the bars add up; totals elsewhere
never include misc.

**Provider legend.** `USAGE` (the totals are in the header), then one
line per provider: colored dot, name, sessions, tokens, share of tokens,
cost (strong). Session counts drop first when the line does not fit.

**Stacked column chart.** One column per bucket, each split bottom up by
provider in its color, eighth-cell precise (where two parts meet inside a
cell, the glyph's foreground is the lower part and its background the
upper); any non-zero part gets at least an eighth. The columns share the chart's
width, so it spans its area. X labels under the middle of their columns,
thinned so they never overlap. The label line shows the peak; a
cursor (mouse hover, or `←`/`→`) reverses its column's x label and puts
that bucket in the label line instead: date, each provider's tokens by
dot, cost, shortened until it fits (then the total only).

**Table.** Muted lowercase header, numbers right-aligned, two-cell gaps,
selection reversed. Rows end with the **usage block**, the same in every
view and in this order: `sessions` (where a row spans sessions), `tokens`
(processed, every kind), `cost` (strong). Tokens drop below 72 cells, the
same width everywhere; other columns (models, machine) drop first.
Widths follow one rule (`widgets::fit_cols`): text columns are as wide as
their longest value; with room to spare, share bars grow (to 32 cells)
and the name column takes the rest, so every table spans the body and its
usage block ends at the right edge in every view; short of room, the
widest column is truncated first, so short values stay whole. An optional
column (machines, models, requests) shows only while it fits at its
least width beside the others at full width.

**Key–value block.** Muted key in a fixed column, value after it; a long
value wraps between its facts and continues under itself, never under the
key.

**Chip.** ` text `, reversed when active; a chip's key letter is
underlined (`provider` with `p`).

**Control line.** A label (`VIEW`, `GROUP`, `BY`; `FILTER` and `TOTAL`
too) in a 7-cell column, then its chips, so the choices start in the same
column on every tab.

## Desktop

The desktop app (`desktop/tracti-desktop/src/ui/`) maps the same roles onto
the system theme (light or dark, the system accent) rather than ANSI
colors, and uses the room a window has:

- Tabs become a sidebar (names only); the machines line and Settings sit
  at its foot. The toolbar is the titlebar: the view's title and limit
  alerts on the left, the range as a segmented control and Refresh on the
  right. There is no footer of keys: messages show in a line that appears
  only while there is one.
- Labels are sentence case (`Cache hit`, `Group by`, `Total`), not the
  TUI's capitals; providers are capitalised (`Claude`). Overview opens
  with Spend, Tokens and Sessions as large figures; plans are cards, idle
  windows hidden.
- Meters, share bars and the chart are drawn bars, not glyphs; the usage
  block keeps its columns, right aligned in tabular figures.
- Layout follows the window, by rules rather than sizes:
  - the content is at most 1320 pt wide and centres past that (toolbar
    included), so rows stay readable end to end;
  - one left and one right edge: titles, controls and every row's text
    start and end on the content's edges; a row's hover and selection
    fill reaches 8 pt past them into the margin, and the margin stays
    below the last row when scrolled to the end;
  - plan cards and share panels fill as many columns as fit (cards at
    least 340 pt, panels 340 pt, three at most), each block going to the
    shortest column, so a tall card never leaves a row-sized hole; blocks
    keep their own height;
  - a plan window takes two lines: label, pace and percent, then the
    meter across the card and when it resets;
  - the chart takes the full width, its legend one line above it and the
    peak (or the hovered column) at the right of its title;
  - when a table narrows, bars and secondary columns give way first, the
    name column keeps at least 96 pt, and tokens drop below 680 pt.
- Controls are native in shape: segmented controls (range, Tree/List,
  Explore's time breakdown, settings), switches, buttons. Selection is a
  filled row; every row, chip and path step is clickable, and the TUI's
  keys still work. Forms (allocations, Explore's picker) are inline, not
  overlays. Explore folds its filter dimensions behind `Add filter`.
- Settings is a view of grouped cards (see [the user guide](../desktop.md)).
- Flat sessions show the detail beside the list when the window is wide.
- Jobs (desktop only) shows the selected job's detail beside the queue
  when the content is at least 900 pt wide, else below it.

## Screen

```
 tracti   $4,229.00* · 7d                 ▲ 1 over   ● 3 machines · 7s
  Overview  Sessions  Projects  Models  Machines  Explore  Efficiency  Compute Usage

 …body, one cell of margin each side…

 ⏎ open   a allocate                                      r range   ? help
```

- **Width.** The screen is laid out at most 160 cells wide; past that,
  header to footer sit in a 160-cell column, centered, so rows stay short
  enough to follow and a wide terminal shows the 160-cell layout.

- **Header.** Left: total API-equivalent cost in range (`*` if some is
  unpriced) and the range. Right, dropped right to left when narrow:
  allocation alerts, unreachable peers, the live dot with the machine
  count (or `via host` for a remote server), and freshness: `syncing`
  while a sync (a rescan) runs, else the age of the data. Views loading
  never show here.
- **Tabs.** The active name is bold in the accent color. Narrow terminals
  reduce spacing first, then abbreviate inactive names to four letters.
  Keys `1`–`8` are in the help.
- **Footer.** The current view's keys on the left, `r range` and `? help`
  on the right. Messages replace it for a few seconds (errors in danger).
- **Loading.** Data syncs on the timer, on `R` (which also pulls peers and
  polls meters now) and on live events; after each sync the current view
  reloads first and every other view is preloaded behind it. Switching
  views never asks again for what was loaded since the last sync, so it is
  instant; a view whose question changed (range, grouping, filters) loads
  just itself. A sync that stored no rows keeps what is shown, unless it
  is older than five minutes.

## Views

**Overview.** Plans (account cards in columns, as many as fit; at most
three fifths of the height), then allocation alerts if any. Then usage:
the provider legend beside the stacked daily-tokens chart (legend above it
when they do not fit side by side). Then share panels: projects, machines
(both with misc) and models, three a row from 120 cells, two from 72,
else stacked. Recent sessions last, as many as the room left holds (up to
ten), one aligned line each: live dot, age, provider (in its color),
project, machine, title (muted), cost. Provider and machine show only when
the list has more than one; when narrow the title shrinks first, then the
machine goes, then the provider shortens to two letters (`cl`, `cx`, `ag`).
Each section shows while it fits, in that order.

**Sessions.** Two views of the same sessions, switched with `v` and
remembered: a `VIEW  tree  flat` line on top, the current view reversed
(`v` is in the footer). The tree is the default, since it carries allocations.

*Tree.* Account → project → session → subagents (usage without an
account: the provider, `· no account` muted). Columns: name, plan
(an account's plan use over the range, `43% wk`; a misc node's estimate,
`~26% wk`), last, tokens, cost (a misc node's: its
estimate, `≈$6.20`, muted), limit (the worst allocation, only when
allocations exist). A misc node without an estimate is not listed
(unless it has an allocation). Below: the selected node's
allocations as bars, then the edit form or delete prompt.

The desktop keeps the active limit editor or removal confirmation outside
the scrolling tree. Both clients show the target and a discard action
when a draft's node disappeared or its original allocation changed. Antigravity
has separate Gemini and Claude/GPT misc rows. Percentage warnings name
the affected pool.

*Flat.* Every session in range, latest first, in the order of every
session list: last, provider (only with several), project, machine (only
with several, while it fits), title (takes the room left; untitled:
provider and a short id, muted), models (wide), tokens, cost. Detail beside
(≥140 cells; the list keeps 55%) or below: title, where, models, active, cost and tokens with
their breakdown muted, cache, launches, children.

**Projects.** Share bar per project, machines, last, sessions, tokens,
cost. Directories outside any repository (and `no project`) are muted,
their paths shortened from the middle (`~/…/RDS/HW3`); a note under the
table counts them (`tracti projects --unresolved`).

Project names everywhere: a repository's name; a name several projects
share gains its owner (`me/app`) or machine (`~ (laptop)`). Machine names
in narrow columns drop the owner of macOS's default hostnames
(`janes-macbook-pro-2` → `macbook-pro-2`).

**Models.** Share bar per model, `via` (the provider it ran through, its
dot in the provider color; `2 providers` muted when several, each then on
its own `└` line below with a muted bar), requests and cache hit (when
they fit beside the longest name), last, sessions, tokens, cost. `⏎`
explores the line by project (filtered by model, and by provider on a
provider's line or when there is one).

**Compute Usage.** The TUI shows one row per machine
with a dot (accent when every reading is fine, warn or danger for the
worst one, warn when the sample is stale), seen, CPU %, an hour of CPU as
a sparkline, CPU temperature, load, memory, swap, the main GPU's use,
sparkline, VRAM and temperature, disk and uptime, then the hardware.
Another GPU gets its own indented row. Readings at 85 % (or 85 °C) and up
are warn, at 95 danger. Columns drop when narrow, least useful first
(hardware, uptime, swap, load, disk, the sparklines); a sample older than 2
minutes is muted, and machines that never reported are named on a muted
line under the table. The section reloads every 10 s while shown
(samples send no update events). The desktop shows a card per machine
instead: a meter per resource and two hour-long column charts.
The desktop hides the range selector here because the charts cover a
fixed hour.

**Jobs** (desktop only). A line with the orchestrator, `N running · M
queued` and the age (warn `stale · as of …` with the error line in danger
when a refresh failed). Nodes: dot (accent ready, faint draining, warn
blocked or fence pending), name, condition (`fence pending` in warn while
a forced loss waits for its fence), last contact, then CPUs, memory and
GPUs reserved against capacity: a meter (accent while the node is ready,
faint otherwise; never warn, a full node is not a fault) beside
`6/16`-style figures of one width so the meters line up; a node with no
reported capacity shows plain reserved figures in the same columns, faint
at zero, and one without GPUs in its pool `–`. Then jobs. GPUs and jobs
drop below 760 pt.
Queue: group label rows (`Running · 2`), then state (accent running, danger
failed or lost, warn uncertain or cancelling), number, name, and as width
allows project, priority, node, requested resources, then time and result;
a queued job's result is `waits: reason` in warn. The detail lists the
job's fields, the cancel control (a confirmation card), the log (mono,
pinned to the bottom, every control and format character escaped; `last
256 KiB` in its aside when older output is not shown), attempts and the
last eight events. Settings › Jobs has two rows: Orchestrator (the field
shows the address in use; the line under it says where it comes from)
and Credential (a masked field and Save; the line says only whether one
is saved, warn when none is, and a refused save adds a danger line).

**Machines.** At narrow widths the desktop's machines table drops the
version column and the accounts table drops the account id, so names keep
96 pt. Each machine has a status dot (accent fresh, warn lagging
or unreachable), os, version, last seen, lag, then its usage in range;
peers that failed to pull on warn lines below. The section aside says
whose database it is and how many peers it pulls. The detected accounts,
then providers with usage but no account on disk, each with its usage
(an unknown plan is `–`).

**Explore.** Two lines, then the table and a `TOTAL` line:

```
all usage › provider claude › project tracti                     t per day
BY      provider   account   machine   project   model¹   session²  …
```

- The path: the filters as levels (`⌫` goes up one, `X` to all usage);
  the time bucket on the right, when there is one.
- The dimensions: a cursor (accent, underlined) moved with `←`/`→`;
  `space` groups by it. Grouped ones are reversed, numbered by column
  order when there are several.
- The table: period, the grouped dimensions (as wide as their values;
  the last takes the room left), a share bar, the usage block. `⏎` drills in (filters by the row, groups
  one level down). With nothing grouped, a hint says how.
- `/` replaces the table with a picker: `FILTER project › al`, the values
  of the cursor's dimension under the current filters with their cost,
  narrowed by typing; `⏎` filters by the pick.
- `TOTAL`, right under the table: cost, tokens, sessions (and unpriced
  requests, or `tags overlap`, when they apply).

**Efficiency.** `GROUP` chips; cache hit and subagent share as bars,
cache savings (danger when negative), top models, then tokens and cost;
a total row; the selected row's detail (its share of cost, costs and
tokens by kind, cache, subagents) with its model mix, beside the table
from 140 cells (as in Sessions), else below it.

## Copy

- Lowercase everywhere except section labels.
- No sentences on screen; facts joined by `·`.
- Compact times in lists (`now`, `4m`, `19h`, `2d`), full ones in details.
- Costs are API-equivalent at list prices; the help says so once instead
  of every screen saying `api-equiv`.
