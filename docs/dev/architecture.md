# Architecture

`tracti` tracks and allocates usage of agentic coding tools (Claude Code,
Codex, Antigravity) across the machines you use. It breaks usage down by
machine, project and session, and estimates a "misc" share per account for
usage outside any machine (chat apps, cloud agents).

This is the maintainer's guide to the design and the reasons behind it.
See also [data-sources.md](data-sources.md) (the log formats parsers rely
on), [ui.md](ui.md) and [desktop.md](desktop.md).

## Goals and non-goals

- **Track first, allocate optionally.** Budgets are optional at every
  level; no budget is a valid and default state. Allocations warn, they
  never block.
- **Usage interfaces are clients of one API.** The CLI, TUI, desktop app, HTTP
  server and agents all go through `TractiApi`. Anything one interface can
  do, a script can do too.
- **Metadata only.** Token counts, ids, timestamps, models, working
  directories and (configurable) session titles. Never prompt or response
  text, never auth tokens.
- **Several logins per tool.** Usage is keyed by account, and plans are
  detected automatically.
- **No daemon, no central server.** Every machine scans its own logs when
  `tracti` runs; machines pull from each other over SSH.
- Non-goals: billing reconciliation against provider invoices, cost per
  branch or PR, notifications.

## Two kinds of usage

1. **Token usage from local logs.** Exact, and attributable to machine,
   project, branch, session, subagent and model. Priced at list API rates
   to give an **API-equivalent cost** that is comparable across providers
   (cache reads and writes priced separately).
2. **Plan usage (percent of rolling windows).** Account-wide, including
   usage outside any tracked machine, but with no attribution. Codex writes
   these readings into its own logs; the providers' usage endpoints are
   polled too (see [Plan meters](#plan-meters)).

**Misc = plan % used − % explained by local tokens.** That needs a learned
cost→% factor per account and window, so misc is an estimate and is shown
with its uncertainty (see [Misc](#misc)).

## Data flow

```
 every machine                                  the machine you look from
┌────────────────────┐   ssh peer               ┌──────────────────────────┐
│ its own logs       │   tracti sync export     │ tracti <cmd> / tui / app │
│   → scan (on use)  │ ◀─────────────────────── │ - scan its own logs      │
│ its own SQLite     │ ───────────────────────▶ │ - pull each [[peers]]    │
│ (own rows + pulled)│   JSON lines: its rows   │ - merged SQLite, API     │
└────────────────────┘                          └──────────────────────────┘
```

Within one machine: **collect** (discover files, parse new complete lines,
detect accounts and plans, resolve projects) → **store** (idempotent
ingestion into SQLite) → **engine** (pricing, attribution, aggregation;
implements `TractiApi`) → **interfaces** (CLI, TUI, `tracti serve`, the
desktop app, agents through the CLI).

- A machine that lists `[[peers]]` pulls their usage when it needs fresh
  data: before each CLI answer, and every 30 s in the TUI and desktop app
  (on a thread with its own connection, so a slow peer never blocks the
  screen; it reads `[[peers]]` from the config file before each pass, so
  edits apply without a restart). Any machine can be the one you look
  from; nothing is relayed.
- An offline peer keeps the data last pulled from it. Failures are recorded
  per peer (`tracti status`), and automatic pulls leave a failed peer alone
  for two minutes so a sleeping laptop does not slow every command.
- `tracti serve` (optional) serves the same API over HTTP for `tracti
  --remote` and other clients; it rescans on change and pulls every minute.

## Crates

| Crate | Role |
|---|---|
| `tracti-model` | Shared types, `TractiApi` and `JobsApi`. Serde + JSON Schema. No I/O. |
| `tracti-jobs` | [Compute jobs](jobs.md), a local queue and scheduler host, local and SSH transports, a fake worker and a Linux Docker worker. |
| `tracti-collect` | Log discovery and incremental parsers per tool; account and plan detection; project resolution; plan-meter polling; resource sampling. |
| `tracti-store` | SQLite schema, migrations, idempotent ingestion, aggregation queries. |
| `tracti-tailnet` | Bounded local Tailscale CLI calls and direct same-owner checks for jobs. |
| `tracti-engine` | `Engine`: scanning, pricing, attribution; implements `TractiApi` locally. |
| `tracti-sync` | Machine-to-machine sync: `export` (peer side), pull over SSH, file watcher, the background sync loop. |
| `tracti-server` | `tracti serve`: HTTP API over the engine; SSE; Tailscale WhoIs. |
| `tracti-release` | GitHub release lookup, version comparison and local package installation. |
| `tracti-client` | Blocking HTTP clients for `TractiApi` and `JobsApi`, shared jobs client configuration, paths and endpoint credentials. |
| `tracti-view` | What the TUI and desktop share: plan cards, usage shares, compute readings (levels, staleness, sparklines), ranges, formatting, the request worker and its cache. |
| `tracti-tui` | ratatui UI over `TractiApi`; its look is in [ui.md](ui.md). |
| `tracti` | The binary: CLI commands, `tui`, `pull`, `serve`, `sync export`, hooks and the agent skill. |
| `desktop/` | The desktop app (Rune), a separate workspace; see [desktop.md](desktop.md). |

**Rule: interfaces never touch the store.** If a usage interface needs
something, it becomes a `TractiApi` method (with its types in
`tracti-model`) first. `tracti-view` exists so the TUI and the desktop agree
on every number and label; it computes from API responses, never from the
store.

Compute jobs have their own `JobsApi` and unsynced `jobs.db`, including
append-only records for queue wait and compute by project and node.
The CLI and desktop share `tracti_client::jobs_config` and the model's
pure text escaping routines. The desktop has no worker dependency. On Linux, the
CLI submits and manages CPU jobs locally or over HTTP. An enabled
scheduler runs in `tracti serve` or a foreground `jobs run --local` and
contacts Docker workers through `jobs agent` locally or over dedicated
SSH connections. See [jobs.md](jobs.md) for the
contracts and recovery rules.

## Sync protocol

A puller runs `tracti sync export` on the peer over SSH (`BatchMode`, a 5 s
connect timeout), writes one `ExportRequest` line to its stdin, and reads
`SyncBatch` lines from its stdout until one says `more: false`.

- Every write transaction takes the next **revision** from a counter and
  stamps it on each row it writes (`usage_events`, `sessions`,
  `meter_readings`, `project_map`, launches). Transactions take the write
  lock up front, so revisions commit in order.
- The exporter scans its logs first, then pages through each table with a
  `(rev, rowid)` keyset cursor, **only its own machine's rows**: usage it
  pulled from elsewhere is never passed on, so every row has one source.
  The exception is allocations, which have no owning machine: every
  machine passes on all the allocation edits it knows, and the latest edit
  of a (node, window) wins wherever it arrives (`updated_at`, then
  `updated_on`); a deletion is kept as a tombstone so it beats older copies.
- The puller stores each batch as it arrives, with the peer's new cursor
  (`peers` table, per SSH destination), so an interrupted pull resumes.
  Initial backfill, incremental pulls and catching up after sleep are the
  same loop.
- Batches carry raw tokens. The puller prices the merged request with
  its own tables. The optional `event_sources` and `session_sources` arrays
  give the account evidence in page order. Older peers omit them. Treat
  those rows as legacy evidence until their owner sends a correction.
- Each database has a random id, sent with the cursor. An exporter whose id
  differs (rebuilt, wiped) ignores the cursor and sends everything, which
  is safe because ingestion is idempotent. A batch naming the puller's own
  machine is refused.
- `SYNC_PROTOCOL` (in `tracti-model/src/sync.rs`) must match on both ends;
  a mismatch fails with a message to install the same version. Bump it on
  any incompatible change to `SyncBatch`.
- A request with `probe: true` asks only who answers: the exporter skips
  its scan and writes one `SyncBatch` with no rows (its machine, version
  and protocol), whatever protocol the request names. The field is left
  out of ordinary pulls and is optional, so it needed no protocol bump:
  exporters older than it ignore it and export as usual, and the prober
  reads the first batch and hangs up.

### Finding and checking peers

`discover_peers`, `probe_peer`, `add_peer` and `remove_peer` act on the
machine itself (`tracti-engine/src/peers/`), so they are `TractiApi`
methods without an HTTP route: `HttpClient` answers them `Forbidden`.

- **Candidates** come from the config's `[[peers]]` (read from disk each
  time, not the engine's copy), `tailscale status --json` (each node's
  MagicDNS name, OS, owner, tags, online, and whether it runs Tailscale
  SSH) and the concrete `Host` aliases of `~/.ssh/config` and its
  `Include`s, each resolved with `ssh -G`. They are merged by host name so
  one machine is one candidate: an alias or `user@host` that names a node
  is that node. Forges (`user git`, github.com, …), this machine, and
  iOS/Android/tvOS nodes are dropped; shared, tagged and offline nodes only
  with `all`.
- **Probing** runs the pull's own SSH command (`peers/ssh.rs`, shared with
  `tracti-sync`'s transport, which is why it lives in the engine) with a
  `probe` request and a 10 s watchdog, every candidate in parallel. No
  answer is classified from the exit code and SSH's stderr (`ProbeState`).
  A destination that resolves to a node's MagicDNS name gets
  `StrictHostKeyChecking=accept-new`: WireGuard already authenticates the
  node, so trust on first use adds nothing to trust. An OS host name could
  resolve on the LAN instead, so it does not count; a changed host key is
  never accepted.
- **Editing** goes through `toml_edit`, so comments and order survive; the
  result must parse as a `Config` before it replaces the file (written to a
  temporary file, then renamed). Removing a peer also deletes its row in
  `peers` (cursor, last error): its pulled usage stays, and re-adding it
  pulls from the start, which ingestion makes harmless.

### Versions and releases

`TractiApi::available_update` checks the running client's version, including
in remote mode. Both implementations call `tracti-release` locally.
`tracti-view::updates` runs one lookup at a time outside the data worker.
Both UIs request a check on launch, every six hours, and after a gap of
at least 30 seconds between UI ticks (a wake heuristic that also catches
a suspended process). A desktop manual check shares an in-flight request.
Usage refreshes never trigger a check. Failures leave existing notices
intact. The TUI remembers which tag was dismissed for the session.

The desktop requests the selected channel through `TractiApi`. For a
paired check it asks for the feed relative to `0.0.0`, then compares each
installation independently. The UI stores the channel and CLI selection
in `desktop.toml`. A missing CLI selection preserves a previous desktop-only
auto-update opt-in. The TUI follows its compiled channel.

`tracti-release::install` uses the compiled repository URL, validated tag
and fixed platform names. It verifies SHA-256 manifest entries, stages
only expected files beside each destination and checks the macOS bundle
identifier and signature. Verification relies on GitHub and the publisher.
A local `--install` stages files from the running package. First install
uses a no-replace rename. Both upgrade paths exchange the signed
`Contents` directory in the existing Mac bundle, preserving the directory
referenced by Dock bookmarks. Linux and CLI upgrades exchange executables.

Both packages finish staging before a paired commit. The updater locks
and checks the original installations, exchanges the CLI first and rolls
it back on desktop failure. The two paths are separate transactions.
Only a manual desktop install requests an immediate restart. Linux uses
the saved path and Rune's parent handoff because the previous executable
has been unlinked. On macOS a helper waits for the parent to exit before
asking Launch Services to open the installed bundle normally.

To cut a stable release, set the workspace versions in `Cargo.toml` and
`desktop/Cargo.toml` together, adjust incompatible path dependency versions,
regenerate both lockfiles and run CI on the commit. Push a matching
`vMAJOR.MINOR.PATCH` tag. The [release workflow](../../.github/workflows/release.yml)
checks both versions, builds native Linux and macOS archives for the CLI
and desktop, and publishes them together with SHA-256 checksums and
generated notes. The macOS bundle uses the existing ad hoc signature.
Then set the next patch version on `main`, before merging anything else:
`X.Y.Z-dev.N` sorts before `X.Y.Z`, so `main` always carries the version it
is working towards. `scripts/check-development-base.sh` fails a Development
build whose version already has a release tag.

Development publication is disabled unless the repository Actions
variable `TRACTI_PUBLISH_DEVELOPMENT` is `true`. A push to `main` must
pass both CI matrices. The reusable release workflow stamps
`TRACTI_BUILD_VERSION=MAJOR.MINOR.PATCH-dev.RUN_NUMBER` into both builds.
The rolling `development` prerelease title is the version prefixed by `v`.
Versioned archives and `SHA256SUMS-v…` are uploaded before changing the title.
The listed source commit in the release notes identifies the build.
Publishing is serialized. GitHub can replace a pending publish job with a
newer one. Older run numbers cannot supersede newer releases. The previous package
set remains available for in-flight downloads. Run
`scripts/test-development.sh` to check publication offline. Stable ignores
all prereleases. Both channels only ever offer a higher version, so someone
on Stable `X.Y.Z` gets no Development build until `main` carries the next
version. The publisher checks for a release tag again before it publishes,
and refuses a version lower than the one already in the channel.

Every sync batch, probes included, carries `MachineInfo.version`.
`machines()` and probes report it. Only the sync protocol number determines
compatibility. Release checks leave peers alone.

Why pull over SSH: no daemon, no open port, any machine can be the one you
look from. The cost: an offline peer shows its last-pulled data, and "live"
is a 30 s poll.

## Identity and access

Pulling is SSH: whoever can run `tracti sync export` on a machine can read
its usage metadata, and nothing more is exposed. A key restricted to that
command (`restrict,command="… tracti sync export"` in `authorized_keys`) is
enough; see [multi-machine.md](../multi-machine.md). Pulled usage is
recorded under the machine name the peer reports, so names must be unique.
A machine's name is detected once and remembered in its database.

`tracti serve` resolves every non-loopback caller with `tailscale whois`;
only nodes owned by an allowed login (default: this node's owner) may call.
Loopback callers are trusted unless relayed by a proxy (`X-Forwarded-For`,
`Tailscale-User-Login`, …). The usage API is read-only except `PUT`/`DELETE
/v1/allocations`. Browser requests are refused (any `Origin`, a `Host` that
is not an IP, `localhost` or the machine's own names, a non-JSON `PUT`), so
a web page can neither read nor write it.

The separate opt-in [jobs routes](jobs.md#job-http-api) have their
own owner check and require a bearer credential on every request.

## API

Usage has one Rust trait (`tracti_model::TractiApi`) and two transports, `Engine`
(local, in-process) and `HttpClient` (`tracti serve`). The CLI's `--json`
output is exactly the API response, so the CLI is a scripting interface,
and `tracti schema` prints the JSON Schemas. Each method's endpoint is in
`tracti-model/src/api.rs` (`routes`): `usage`, `sessions`, `session`,
`tree`, `accounts`, `machines`, `projects`, `unresolved`, `meters`,
`status`, `meter_history`, `forecast`, `resets`, `misc`, `efficiency`,
`allocations` (`GET`/`PUT`/`DELETE`), `check`, `system`, `pricing`, and `GET /v1/events` (SSE,
`UpdateEvent`). Release checks and peer methods are local only (see
[Finding and checking peers](#finding-and-checking-peers)).

`GET` and `DELETE` endpoints take their query type as a flat query string
(lists as repeated keys: `group_by=project&group_by=model`); `PUT` takes
JSON. Errors are an `ApiError` JSON body with status 400, 403, 404, 503 or
500. Sync is not part of the HTTP API.

**`usage` is the flexible query.** `group_by` any of `provider`, `account`,
`machine`, `project`, `session`, `model`, `branch`, `tag`; `filter` by any
node ids (OR within a kind, AND across kinds; a session filter includes its
descendants); an optional `bucket` (hour, day, week, aligned to the
caller's UTC offset); a time range; a limit. Grouping by session groups by
root session. Most views, scripts and agent questions are this one call.
Grouped by `tag`, a request counts under *each* tag of its launch
(untagged usage has the key `""`), so rows can sum to more than `total`,
which counts every request once (a separate ungrouped query). Efficiency
cannot be grouped by tag, since its rows must not overlap.

### Node ids

Everything addressable has a typed string id, so any endpoint that takes a
node accepts any kind:

`acct:<provider>:<id>` · `proj:<id>` · `machine:<name>` ·
`sess:<provider>:<id>` · `provider:<p>` · `model:<m>` · `tag:<t>` ·
`misc:<provider>:<account>`

Project ids are the normalized remote (`github.com/owner/repo`),
`local:<machine>:<root>` for a repository without a remote, or
`dir:<machine>:<path>` for a directory outside any repository;
`proj:unassigned` selects usage with no known directory. A misc node is
an estimate without per-request rows: `usage` cannot be filtered by it (use
`tree` or `misc`), but `check` and allocations accept it.

`tag:team` matches the tag `team` and every tag below it (`team/lane-3`),
by whole `/` segments and case-sensitively (in SQL a range on the binary
collation, `tag = t OR (tag > 't/' AND tag < 't0')`, so `_` and `%` are
plain characters).

### Agents: the `tracti` skill

Agents use the CLI rather than a separate protocol: `--json` prints the API
response. `tracti skill install` writes a stub `SKILL.md` ("run `tracti
skill guide`") into each agent's user skills folder; the guide is compiled
into the binary (`crates/tracti/src/skill/guide.md`), so it cannot drift
from the installed version, and a test checks that every command it names
exists. A marker line lets install and uninstall touch only tracti's stub.

## Attribution

### Projects

A project is a git repository. A working directory maps to one, in order:

1. **Rules**: `[[rules]]` path globs in the config (first match wins).
2. **Git on disk**: walk up to `.git` (a directory with a `HEAD`, or a
   `.git` file); linked worktrees (`.git` file → `gitdir` → `commondir`)
   fold into the main repository; id from the `origin` remote.
3. **Deleted directories**: strip known worktree layouts
   (`…/.claude/worktrees/<x>`, `…/.worktrees/<x>`), else use the nearest
   existing ancestor if it is inside a repository (never the home directory
   or a repository rooted at or above it).
4. **Tool metadata**: e.g. Codex `session_meta.git.repository_url`.
5. Otherwise **the directory itself** (`dir:<machine>:<path>`, method
   `directory`, named by its path with `~` for a home directory), listed by
   `tracti projects --unresolved`. It is derived, not evidence: exported to
   peers as unresolved, and each store derives the same id from the
   machine and path.

Names that collide are told apart where projects are listed (the engine's
project names): a remote's owner (`me/app`), else a machine-scoped id's
machine (`~ (laptop)`).

Mappings are stored per (machine, directory) and recomputed on every scan,
so new rules apply to past usage. Each machine resolves its own directories
and exports the result; a puller applies its own `[[rules]]` on top. A
mapping backed by evidence (git, tool metadata) is never downgraded once
the directory is gone, unless the disk refutes it (a `local:` repository
whose root still exists but is in no repository).

A worktree can be created and deleted between two scans. So the
`SessionStart` hook spools the session's directory and its repository's
root (for a linked worktree, the main checkout, which outlives it); the
scan resolves that root and stores the directory's mapping as `git`. When resolution behavior changes, bump
`RESOLVER_VERSION` in `tracti-engine/src/lib.rs`.

### Accounts

Claude `session-owner` lines and Codex `creator_account_id` name the
account per session; Antigravity's comes from its CLI log (see
[data-sources.md](data-sources.md)). Usage with no recorded owner falls back
to the machine's only login for that tool, if it has exactly one.

### The session tree

Usage rolls up `account → project → session → child sessions`. When a
session spans logins, each account shows just its own requests. Exploring
a project or session from the tree keeps that account filter. Each
metered pool gets a `misc` child outside the measured totals. Children
are Claude subagents (`…/subagents/agent-<id>.jsonl`),
Codex threads spawned by `spawn_agent` (`parent_thread_id`), and
continuations (compaction, resume, fork).

A child session counts toward the project of its **root** session, even if
it worked in another directory, so `usage`, `projects` and `tree` always
agree. Each store derives the root itself (`sessions.root_session_id`; not
synced). Allocations hang on nodes of this tree.

### Launches and tags

So any launcher can place its sessions without integrating with tracti,
each session start is captured as a **launch**. `tracti hooks install` adds
a `SessionStart` hook to Claude Code and Codex, `<abs path>/tracti hook
session-start --tool …` (absolute, since agents started from GUIs may lack
`~/.cargo/bin` on `PATH`), appended after other hooks because Codex keys
hook trust by position. Edits keep other keys in order, back the file up
and write atomically.

The hook reads the tool's stdin JSON (`session_id`, `source`, `cwd`),
`TRACTI_TAG` (tags, hierarchical by `/`) and the program names of up to 8
parent processes (never command lines or environments), and appends one
`SessionLaunch` line to the **launch spool** `launches.jsonl` next to the
database with a single `O_APPEND` write. It never opens the database for
writing, so a scan or an old database cannot fail a session start. Scans
read the spool incrementally (byte offset and inode in `meta`); launches
are keyed by `(provider, session_id, started_at)` and sync like usage.

**Usage at time t of session S belongs to the launch in effect**: S's
latest launch at or before t, else S's earliest launch. A session without
launches of its own (a subagent, a continuation, a session from before the
hook) uses its root session's launch in effect at t. So resuming with other
tags splits a session's usage instead of moving all of it. Queries join the
launch in effect only when they group or filter by tag, so other queries
cost what they did.

**The over-allocation warning** is the only thing tracti shows inside the
agents. The hook opens the database read-only (a schema mismatch skips the
check) and runs `check` on the project and the account; anything at warn or
over becomes one `{"systemMessage": "…"}` on stdout, which both tools show
to the user, not the model. It prints nothing else, ever (plain stdout
becomes model context), and gives up after 1.5 s.

## Subscription history

The store resolves periods per (provider, account) in observation order.
Schema 9 adds `plan_observations` for login changes and tracks which
machine detected a login. The first scan uses the profile or credential
file modification time, capped at scan time. Repeated scans of the same
label and tier leave the original observation intact. The optional
`plans` stream and cursor in protocol 4 carry those changes from their
owning machine. The account summary remains a fallback for older peers.
A pull never assigns its arrival time to a plan observation.

The existing meter stream supplies historical evidence directly, so a
migration needs no log replay. Codex uses explicit plan-wide readings
when available, with API ahead of logs at the same instant. Otherwise it
uses login history. Claude meter labels come from login metadata, so only
older readings before the first profile observation extend that history.
Adjacent equal display names form one period. Its source and machine refer
to the last confirming observation. The store caches periods by revision.

`Account.plan_history` lists periods oldest first. Current windows start
afresh at each observed transition, including a return to a prior tier.
History points carry the resolved name and period start. Group by period
before grouping by reset time. Forecasts, reset detection, calibration
and plan-based allocations respect these boundaries. Token and cost
queries continue to cover the requested time range.

Codex logs can predate account IDs. For current plan-wide meters,
`Store::meters_at` excludes an anonymous window when a later identified
Codex reading on the same machine reaches or passes its reset. If the reset
is absent, use one window length from observation. Apply the query time
cutoff to both sides and filter before ranking across machines. This keeps
current anonymous windows visible and leaves the raw meter history,
unscheduled resets and peer exports intact.

## Plan meters

A meter is one (provider, account, window length, scope). The scope is
empty for the plan-wide window, `model:<name>` for a model-scoped limit,
`group:<name>` for a group of models with limits of its own (Antigravity),
and `surface:<key>` for an app's share of the window (Claude's
`seven_day_breakdown`). Surface scopes are shares, not limits: forecasts and
checks skip them.

Readings come from Codex logs (`codex_log`), the providers' usage
endpoints (`claude_oauth_usage`, `codex_api`) polled with the login each
tool already has, and `agy usage --json` (`agy_usage`); details in
[data-sources.md](data-sources.md). Tokens are never refreshed, logged or
stored: refreshing would rotate them and log the tool out. Any machine
holding a login polls it, but only when the account's newest reading (any
machine, any source) is older than `[meters] min_interval_secs` (300);
since pulls run before polls, one machine's poll suppresses the others'.
Failures back off in the local `meter_polls` table, with fixed error codes
that can never quote a header.

**History and forecasts.** Readings of one meter are grouped into *window
instances* by reset time: resets within 2 minutes are the same instance
(providers jitter), and a window re-anchored early is marked
`superseded_at`. An idle window (0% with a reset a full window away, moving
on every poll) is read as not started: no reset time, no instance
(`tracti_model::effective_reset_ms`). A forecast uses only the instance
holding the latest reading. Pace = used / (100 × elapsed fraction), omitted
before 1% (≥ 5 min) of the window. The burn rate is the change over the
last fifth of the window (1–24 h), since readings are a step function; with
too little change it falls back to the window average. Projections
extrapolate to the reset; a window at 100% reports when it first got there.
A meter whose window has reset is `stale`: no pace or projection.

**Resets.** `resets` lists each meter's next reset (`scheduled`, `passed`
or `not_started`) and *unscheduled* resets: a used instance followed by one
starting at least 10 minutes before its reset time. Drops inside one
instance are not resets (concurrent Codex sessions interleave snapshots).
The search starts 8 days before the range, so a weekly window is seen whole.

## Misc

The factor (plan points per USD of API-equivalent cost) is learned per
account, quota pool and window length. Within a window, each stretch over which the
meter rises 5 points (2 for 0.1% readings) is compared with that account's
local cost on every machine over the same stretch. Untracked usage only
adds to the meter, so the factor is a low quantile of these ratios: the
25th percentile on the plan-wide meter, or the median on Claude's
`surface:claude_code` share when reported. Samples pool over past windows of
the same plan (4 weeks back, 8 for weekly windows), weighted by recency
(14-day half-life); at least 3 stretches and $0.50 of local cost are needed.
Misc is `used − factor × local cost` as of the latest reading, with a band
from the factor's spread and a confidence.

`QuotaPool` pairs Gemini requests with the Antigravity default scope and
Claude/GPT requests with `group:3p`. Model suffixes such as effort levels
do not change the pool. Skip calibration intervals that contain an
unidentified model or a missing price in that pool. A missing model can
affect both pools. Suppress misc estimates over affected intervals.
Each pool gets its own tree child and independent resets. A combined
Antigravity account has no single percentage.

**Misc over a range** (the tree's `misc:` nodes) uses the account's weekly
meter: its rise summed over the window instances the range touches, minus
factor × local cost over the same stretches, never below 0, with an
estimated $ = misc ÷ factor. The estimate lives in `TreeNode.plan` and is
never added into totals: it is shown beside measured usage, not inside it.

## Allocations and check

Optional limits on accounts, projects, machines, sessions, providers, tags
and misc nodes, per window (`five_hour`, `weekly`, `day`, `month`), in
API-equivalent USD or in plan percent. Track-and-warn: nothing is blocked.
They live in the database (not the config file), are edited through the API
and sync with the latest edit winning.

A local edit reads its previous value, including a tombstone, under the
same immediate transaction as its write. The timestamp advances by at
least one stored millisecond even if a peer clock is ahead. An omitted
note preserves the live value. Blank clears it. A successful write returns
the value committed by that edit. The desktop keeps the original node,
window and allocation in the draft and rechecks them on submit.

`check` evaluates a node's own allocations and those of every node whose
usage contains it, nearest first: session → parent sessions → the tags of
its current launch (each followed by the tags above it) → root session's
project → account → machine → provider; project → each account it is used
under → their providers; tag → tags above → accounts → providers; account →
provider; misc → account → provider. `five_hour` and `weekly` follow a
*reference account* (the node itself, else the account with most of its
usage in the last window length): its current plan window, or a rolling
window when there is no reading. `day`/`month` are the caller's local
calendar periods. Used % is the meter itself for an account; for other
nodes it is their cost × the misc factor, and a percent limit without a
factor is `unknown`. Below 80% is ok, below 100% warn, else over. Local CLI
read commands print one stderr line per allocation at warn or over.

Each check takes a single clock reading. SQL usage queries end at the
next millisecond (exclusive), and meter selection ignores future
observations before ranking. The `unknown` account key matches a null
owner. It can carry a dollar limit and has no reference meter. For
Antigravity, a percentage limit has separate statuses per quota pool.
Provider and account checks use the reported meters. Other checks use
the reference account's pool-specific costs and factors. Combined USD
checks roll over the last five hours or seven days.

## Efficiency

`efficiency` groups like `usage` (not by model: each row carries its model
mix) and reports cache hit ratio, cache savings, subagent cost share and
output/prompt ratio, from the stored costs so rows agree with `usage`. Cache
savings are the cost at the uncached input rate minus the actual cost:
negative when cache writes outweigh the reads.

## Pricing

`PriceBook` starts with a compiled snapshot in `pricing/*.toml` (USD per
1M tokens, with source and date). The engine overlays exact model IDs
from the [models.dev provider catalogs](data-sources.md#model-prices).
The configured user file has the highest priority. Provider routing,
prefixes and aliases stay local. `TractiApi::pricing` (`GET /v1/pricing`)
returns the effective tables with rates, source and refresh status.
Reading the API never starts a download.

The local CLI and the existing UI and server background workers call
`Engine::poll_pricing`. Codex uses two independently refreshed catalogs.
OpenAI prices native IDs. OpenRouter prices exact `vendor/model` IDs,
without date or effort suffix removal. Use `feed.url` to distinguish
the two Codex tables. The cached keys for the original three catalogs
stay unchanged, with `openrouter` added as a fourth key.
Each catalog is due after an hour, or 15 minutes
after failure. The check sends the ETag of the last accepted download, and
a 304 confirms the stored quotes. Rates can have a start date and only the
ones in effect are stored, so the first check of each UTC day sends no ETag
and downloads the catalog again. So do an explicit refresh, a changed
baseline and a cache with damaged quotes.
A one-minute lease in SQLite `meta` coordinates clients.
The engine downloads in parallel outside the transaction, then checks the
lease again before publishing. Missing IDs or incomplete replacements
keep their previous rates. The local `pricing:models.dev:v2` record holds
normalized prices, last-seen times, attempts and errors. Opening a writable
engine selects the compiled tables and user overrides for the database.
The parsed baseline lives separately in `pricing:base:v1` so a running
client can apply a new override on its next write and a removed override
reveals the underlying feed price. Both records stay out of peer sync.

The engine fingerprints rates, tiers, matching and routing rules. Refresh
times and feed errors alone leave costs untouched. A change reprices all
requests at the current list rates in the same transaction as the catalog
and fingerprint. Scans and pulls check the fingerprint inside the write
transaction so long-lived clients pick up changes from other processes.
Efficiency reads the rates and request aggregates in one SQLite snapshot.
The store merges each
token bucket by maximum and replaces an unknown model or numeric enum
with a resolved name. The engine prices those merged fields once in the
write transaction, replacing all cost columns and pricing flags together.
The `v2:` fingerprint forces a one-time repair. Repricing uses the provider
column and leaves raw sync revisions alone. Replaying an unchanged
request also leaves its revision alone.

- To regenerate the offline tables, run
  `cargo run --locked -p tracti-engine --example pricing_snapshot -- OUTPUT_DIR`
  in a checkout, using an empty output directory. The example uses a
  temporary database and the same adapter as a live refresh. It retains
  local fallbacks and bundles entries with published cache-hit prices.
  Review the diff against `pricing/` before replacing the files.
  Check both standard and long-context rates
  against the provider's pricing page. Built-in tests check for input,
  cache-read and output rates in every listed tier. Check for missing
  model IDs separately with [usage by model](../usage.md#price-coverage).
- A cache rate the provider does not publish is omitted, never invented:
  those tokens are metered at the model's input rate and the cost carries
  `estimated: true`, which propagates through every sum
  (`UsageRow.estimated_requests` counts them; the CLI prefixes `~`).
- Drop a date suffix (`-20251001`) before matching model IDs. In each
  table, try the exact ID, then the exact ID without a reasoning-effort
  suffix (`-high`, as Antigravity names Claude models), then the longest
  matching prefix (a trailing `*`).
- A provider that serves other makers' models (Antigravity: Claude and GPT)
  lists their providers in its table's `[meta] priced_from`; models it does
  not price itself are priced from those tables, at the makers' list prices.
- Requests for unknown models are counted but reported as unpriced.

## System resources

The Compute Usage view, `tracti compute` and `GET /v1/system` show
each machine's CPU, memory, swap, GPUs, temperatures, disk, load and
uptime. With no daemon, each machine samples itself
(`tracti_collect::system::Sampler`; sources in
[data-sources.md](data-sources.md#system-resources)):

- the background loop of the TUI and the desktop app every 5 s
  (`SAMPLE_EVERY`), between its pulls; `tracti serve` likewise;
- `tracti sync export`, once per export, on a thread while it scans; the
  sample goes in the **first batch** (`SyncBatch::system`);
- `tracti compute`, once before it answers.

So a peer is as current as its last pull (every 30 s while a client is
open), and the view shows each sample's age, muted after 2 minutes.
`SyncBatch::system` is optional in both directions (serde ignores unknown
fields), so it needed no `SYNC_PROTOCOL` bump: an older peer neither sends
nor reads it and shows as reporting nothing.

Samples are a local cache, outside the revision-stamped sync tables and
never passed on: `system_latest` keeps each machine's newest full sample
(JSON; an older sample arriving late does not replace it), and
`system_points` keeps compact points (CPU, memory and main-GPU use, CPU and
GPU temperature) keyed by (machine, time), pruned after 24 hours. A stored
sample is not counted as a pulled row, so it sends no `UpdateEvent` and
does not reload every view; clients reload Compute Usage on their
own 10 s timer while it is shown. Sparklines average the points into time
slots over the last hour, leaving slots without points empty (no client
was sampling, or the peer was unreachable).

## Storage and migrations

SQLite (WAL) at `~/.local/share/tracti/tracti.db` (`$TRACTI_DB` or
`--db`), the same schema on every machine: its own rows plus those pulled
from peers. The main tables: `usage_events` (one row per request, keyed;
duplicate token counts merge by maximum), `sessions`, `accounts`,
`meter_readings` (a time series), `project_map` (per machine and
directory), `files` (incremental cursors and parser context), `peers` (pull
position), `allocations`, `session_launches`, `system_latest` and
`system_points` (resource samples, see below), and `meta` (revision
counter, database id, machine name).

Schema 10 tracks evidence for each event and session account. A recorded
owner takes precedence over an inherited session owner, which in turn
beats a sole-login guess. A late Claude owner repairs earlier guesses for
the same session and its subagents on the same machine. Recorded requests
keep their own owners across account changes. Corrections advance both
session and event revisions. Claude and Antigravity cursors reset once to
recover recorded owners and model names from available logs. Upgrade and
scan the machine that owns the logs to send repairs to peers.

Schema changes are new entries appended to `MIGRATIONS` in
`tracti-store/src/schema.rs`; an applied migration is never edited.
An older build refuses a newer schema. `Store::open` takes the write lock,
copies the database to `tracti.db.vN.bak` beside it, N being the schema it
had, and applies all pending migrations in that one transaction, so nothing
is written between the copy and the upgrade. Other processes opening the
database wait. If the copy fails, the database is not migrated. Afterwards
that copy and the two newest others are kept. The copy has no database id, so peers pull a restored database
from the start instead of skipping rows recorded after the restore.

## Invariants

- **Idempotent ingestion.** Every record has a stable key (Claude
  `message.id` + `requestId`, Codex `response_id`, …), so `tracti scan
  --full` or re-pulling a peer never double counts. Dedup changes need a test.
- **Incremental parsers.** A parser consumes only complete lines from a
  byte offset (or, for Antigravity's databases, the generations after the
  last one read plus those not final yet) and carries state between passes
  in its per-file context. A parser fix that means files already read must
  be read again bumps that provider's `tracti_collect::parser_version`: the
  engine then drops the provider's cursors once (meta key
  `parser_version:<provider>`), and stable keys keep the re-read exact.
- **No prompt or response text, no tokens.** Metadata only; tests assert
  secrets do not leak.
- **Disjoint token buckets.** `input` is uncached input; cache reads,
  cache writes and output are separate. Provider semantics (Codex's input
  includes cached input) are normalized in the collector.
- **UTC everywhere.** Timestamps are `chrono::DateTime<Utc>`, stored as
  Unix ms; only bucketing and calendar periods use the caller's offset.
