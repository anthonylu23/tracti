# Using tracti

Usage reads scan new local log data (`--no-scan` skips it), pull new data
from [configured peers](multi-machine.md) (`--no-pull` skips it), and
refresh prices and plan meters when due. By default prices refresh hourly
and meter readings after five minutes. Pass `--no-poll` to skip both
automatic checks (see [privacy.md](privacy.md)).
Every command takes `--json`, which prints the
API response unchanged (`tracti schema` prints its JSON Schemas).

For Codex, the next scan picks up both plain `.jsonl` and compressed
`.jsonl.zst` rollouts in `sessions/` and `archived_sessions/`. If Codex
compresses a session after a scan, its usage still counts once.
`tracti serve` watches both formats for changes.

## The commands

```sh
tracti usage                                  # last 7 days by provider and project
tracti usage --by machine,model --since 24h
tracti usage --by project --bucket day --since 2w
tracti usage -f proj:github.com/you/myproj -f provider:codex --by session
tracti sessions                               # recent sessions, subagents rolled up
tracti sessions --live                        # active in the last 10 minutes
tracti session sess:claude:<id>               # one session in detail
tracti tree --depth 3                         # account → project → session (→ subagents), + misc
tracti projects                               # projects by usage
tracti projects --unresolved                  # directories outside any git repository
tracti accounts                               # logins and detected plans
tracti accounts --history                     # when each plan was first observed
tracti meters                                 # plan windows: latest readings
tracti meters --refresh                       # poll the usage endpoints now
tracti meters --history --since 2w            # each meter's windows, with sparklines
tracti forecast                               # pace, burn rate, when each window runs out
tracti resets                                 # next reset of each window per provider; early resets
tracti misc                                   # plan usage outside tracked machines (estimate)
tracti efficiency -b project                  # cache hit, cache savings, subagent share, models
tracti alloc set proj:github.com/you/myproj weekly --usd 200   # optional limits
tracti alloc list                             # (also --percent 20, day/month windows; tracti alloc rm)
tracti check sess:claude:<id>                 # a node and everything above it vs its limits
tracti usage -b tag                           # by TRACTI_TAG tag (a request counts under each tag)
tracti tree --root tag:team                   # account → project → session, that tag's usage only
tracti machines                               # machines, versions, last pull
tracti compute                                # each machine's CPU, memory, GPUs, temps, disk
tracti compute --history                      # … with the last hour as sparklines
tracti status                                 # machines, peers (last pull, errors), plan-meter polling
tracti tui                                    # the terminal UI (docs/tui.md)
tracti pricing                                # effective rates, sources and last update
tracti pricing --refresh                      # fetch all three local price tables now
tracti pricing --no-poll --json               # inspect prices offline
tracti schema                                 # JSON Schemas of the API types
tracti skill install                          # teach your agents to use tracti (docs/agents.md)
```

`--by` (or `-b`) groups by any of `provider`, `account`, `machine`,
`project`, `session`, `model`, `branch` and `tag`, comma separated. `-f`
filters by a node id and can be repeated.

Most reads take `--since 30m|24h|7d|2w|today|all` (default `7d`), or
`--from YYYY-MM-DD [--to YYYY-MM-DD]` (local dates, `--to` exclusive).

## Price coverage

`tracti pricing` lists API-equivalent rates in USD per million tokens.
`CACHE READ` is the price of a cache hit. For a long prompt, the higher
tier applies to the whole request once the prompt, including cache hits
and writes, exceeds the listed threshold. Antigravity reports no Gemini
cache writes, so a missing write price there has no effect.

Local usage reads, `tracti pricing`, the TUI, desktop and server check
[models.dev](privacy.md#model-prices) for new prices once an hour per
provider, so a new model is priced soon after models.dev lists it. Until
then its requests are left out of the cost and the model is named below
the table. An unavailable provider is retried after 15 minutes. Tracti
keeps the last usable rate for a missing or incomplete model, with the
bundled tables available even on the first offline run. A matching entry
in your [pricing file](configuration.md#pricing) takes priority.
When rates change, **all stored usage is recalculated at current rates**.
Past totals can change. A subscription bill can differ from this estimate.

Codex has separate OpenAI and OpenRouter tables. An exact match for a
`vendor/model` ID such as `z-ai/glm-5.3` uses OpenRouter's list price.
The OpenRouter catalog on models.dev can lag behind rates on the routing
service. If the rate differs or another service uses the same ID, set a
local override.
The offline tables include GLM 5.3 and retired GPT-5 and Codex models
whose published rates are absent from the current OpenAI feed.

The first scan after this update rereads local Codex logs. If usage
arrived before the model for that turn, Tracti updates the original
request when it finds the matching turn. For usage from a peer, the
correction arrives after the updated peer scans and you pull again.

`tracti pricing --json` shows each catalog's `feed.url`, `feed.last_success` and
`feed.error`, each model's `source` and `last_seen`, and the full
`long_context` rates where applicable. A partial update lists the older
quotes it kept in `feed.retained_models`. If a provider permanently removes
a rate, you can supply a verified replacement in your pricing file.

Use `tracti pricing --refresh` to
retry immediately, even with automatic refreshes disabled. It requires
a local database and cannot be combined with `--no-poll` or `--remote`.
With `--remote`, `tracti pricing` reads the server's effective prices.

To check historical coverage, run
`tracti usage --since all -b provider,model --json`. Each row reports
`unpriced_requests` for unknown models and `estimated_requests` when a
missing cache rate required using the input price.

## Node ids

Filters, `tracti check`, `tracti tree --root` and allocations name nodes by
typed id:

| Node | Id |
|---|---|
| account | `acct:<provider>:<id>` |
| project | `proj:github.com/owner/repo`, `proj:local:<machine>:/path` (a repo without a remote), `proj:dir:<machine>:/path` (a directory outside any repo), `proj:unassigned` |
| machine | `machine:<name>` |
| session | `sess:<provider>:<id>` |
| provider | `provider:claude`, `provider:codex`, `provider:antigravity` |
| model | `model:<id>` |
| tag | `tag:<t>` (that tag and every tag below it) |
| misc estimate | `misc:<provider>:<account>` (tree, check and allocations only) |
| Antigravity Claude/GPT misc | `misc:antigravity:group:3p:<account>` |

Ids appear in `--json` output (`tracti projects --json`,
`tracti accounts --json`, …).

Use `acct:claude:unknown` to filter or set a dollar limit on Claude
requests with no known owner. This works for each provider. The account
grouping reserves `unknown` for this purpose. A literal ID of `unknown`
appears as `=unknown`, and IDs that start with `=` gain an extra `=`.
If a session switches accounts, its tree rows show only the requests made
on each account. A session-wide limit still covers the whole session.

## The tree

`tracti tree` shows each account's plan use over the range and a misc row
(usage outside your machines, estimated; never added into totals):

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

`plan 130% wk` is the weekly meter's rise over the range, summed across
resets (a range can span several windows). Misc is that minus what the
account's local usage explains; `≈$` converts it back with the account's
factor.

Subagents and continuations count toward the project of the session that
started them, everywhere (`usage`, `projects` and `tree` agree).

A project is a git repository, named after it: a session anywhere inside
a repository (or in one of its worktrees) counts toward it, and the same
repository on several machines is one project (by its `origin` remote). A
directory outside any repository is its own project, shown as its path
(`~/notes`; `~ (laptop)` where the same name appears on several machines),
muted in the TUI and the app; `tracti projects --unresolved` lists those
directories, and `[[rules]]` in the config map one into a repository's
project (see [configuration.md](configuration.md)). `no project` is left
for usage whose directory is unknown. Tables shorten a long path to its
end (`~/…/RDS/HW3`); `--json` has it whole.

## Plans, forecasts, misc and allocations

- **Plan changes.** Run `tracti accounts --history` for the first observation
  of each subscription period, newest first. The dates can lag a billing
  change. Both account commands include `plan_history` in JSON, oldest first.
  Codex reports its plan through usage polls and session logs. These take
  precedence over cached login labels, even when a peer syncs later. Claude
  uses the local profile and credentials. Antigravity currently supplies no
  plan name. An unnamed window alone cannot signal a change.
- **After an upgrade or downgrade**, only windows observed in the new
  period appear in current meters, forecasts and upcoming resets. A missing
  window on its own leaves the plan unchanged. Returning to an earlier tier
  starts a new period too. Use `tracti meters --history` to see earlier
  readings. Plan changes stay out of the early reset count. Allocations,
  token counts and costs are preserved. Percentage estimates need new
  calibration samples. A range spanning plans can show measured use with
  an unknown misc estimate.
- **Older Codex logs** can contain plan readings without a login ID.
  Once the same machine reports an identified plan after one of those
  windows ends, the old window drops out of current meters, forecasts
  and plan cards. Its readings and early resets remain in history without
  being assigned to a login.

- **Plan meters.** Claude's and Codex's usage endpoints are polled with the
  login each tool already has (read-only: `tracti` never refreshes, logs or
  stores tokens). Any machine with a login polls it, but only when the
  newest reading from any machine is older than `[meters]
  min_interval_secs` (300); others get the readings by pulling. Claude also
  reports model-scoped limits (`weekly Fable`) and each app's share of the
  week (`weekly (chat)`). On macOS the Claude login is in the Keychain, so
  Claude is polled from Linux machines only. Antigravity's quota comes from
  running `agy usage --json` (no prompt is sent): the Gemini models' 5-hour
  and weekly limits, and those of its Claude and GPT models (`Claude/GPT weekly`).
  Its account is a hash of the Google login (`g-…`; the email is never
  stored). [privacy.md](privacy.md) says how to turn polling off.
- **Forecast.** `pace` is the share used over the share of the window
  elapsed (1.0× = even); the burn rate comes from the recent trend, else
  the window average; `runs out` is when the window hits 100% at that rate.
- **Resets.** `tracti resets` lists each window's next reset per provider
  (`not started` for an idle 5-hour window: it starts at the next use),
  then the *unscheduled* resets of the last 30 days (`--since`): a used
  window replaced by a new one at least 10 minutes before its reset time,
  i.e. the provider reset the limit early (a bonus reset) or re-anchored
  it. `before` is what the reset gave back.
- **Misc** is plan % used minus what local usage explains, converted with a
  learned %-per-$ factor per account and window; it comes with a range and
  a confidence. For Claude, chat/cowork/other shares are misc outright.
  `tracti misc` reports it per plan window; `tracti tree` over any range.
  Antigravity estimates use separate Gemini and Claude/GPT costs and
  factors. JSON identifies Gemini by an empty `scope` and Claude/GPT by
  `group:3p`. If a request lacks a model or price, affected estimates show
  `incomplete: true` and an unknown misc share. The meter remains usable.
- **Allocations** are optional limits on accounts, projects, machines,
  sessions, providers, tags or misc nodes (measured by the misc estimate),
  per `five_hour`/`weekly` plan window or local `day`/`month`, in
  API-equivalent `--usd` or plan `--percent`. They are track-and-warn: read
  commands print a line on stderr when one is at 80% or over, and nothing
  is ever blocked. They sync between machines (the latest edit wins) and
  can be edited in the TUI, the desktop app and through `tracti serve`.
  An amount edit preserves the note. Use `--note "new text"` to replace
  it or `--note ""` to clear it. Each check uses readings and requests
  through the same instant, including requests in that millisecond.
- **Efficiency.** "Cache saved" is relative to API list prices: what the
  same requests would cost with every cached prompt token billed as
  uncached input (negative when cache writes outweigh the reads).

### Antigravity limits

`tracti alloc set provider:antigravity five_hour --percent 80` checks
the 80% limit separately against each reported Gemini and Claude/GPT
window on each account. Run `tracti check provider:antigravity` to see
the most urgent result first. Each JSON status identifies its `pool`
(`gemini` or `third_party`). Account limits use that login's meters.
Projects, sessions and other subdivisions use each pool's calibrated
share on the reference account. A missing calibration gives `unknown`.
If a pool has recent usage but no reading, its result is also `unknown`.

The pools can reset at different times. Combined five-hour and weekly
dollar limits therefore use a rolling five hours or seven days. A misc
limit follows its own pool. Use `misc:antigravity:<account>` for Gemini
and `misc:antigravity:group:3p:<account>` for Claude/GPT.

## Tags

With the session-start hook installed (`tracti hooks install`, see
[agents.md](agents.md)), a session records a *launch* when it starts,
including its `TRACTI_TAG` tags. A resumed session records another launch.

- `TRACTI_TAG=team/lane-3,exp claude` tags the session (tags are separated
  by commas or spaces). Tags are hierarchical by `/`, so `-f tag:team`
  selects `team/lane-3` too.
- `-b tag` puts a request under *each* of its tags (untagged usage is
  `(untagged)`), so those rows can add up to more than the total.
- Usage at a time belongs to the session's latest launch before it;
  subagents follow the session that spawned them; sessions from before the
  hook was installed are untagged.
- Tags take allocations like any node. `tracti check` on a session includes
  its current tags and the tags above them.

## Checking limits from other tools

Allocations never block anything by themselves. A script, a job runner or
an agent supervisor can ask `tracti` whether a node is over its limit and
decide for itself, either with the CLI:

```sh
tracti check proj:github.com/you/myproj --json
```

or, from another machine or a program that cannot run `tracti`, from
`tracti serve` (see [multi-machine.md](multi-machine.md)):

```sh
curl -s 'http://desktop:7878/v1/check?node=proj:github.com/you/myproj'
```

Both return the same `CheckResult`: the node, the `chain` of nodes checked
(the node, then the nodes whose usage contains it, nearest first), the
worst `state` among them, one entry in `statuses` per allocation found, and
a human-readable line in `warnings` for each one that is not `ok`:

```json
{
  "node": "proj:github.com/you/myproj",
  "chain": [
    "proj:github.com/you/myproj",
    "acct:claude:00000000-0000-0000-0000-000000000000",
    "provider:claude"
  ],
  "state": "warn",
  "statuses": [
    {
      "allocation": {
        "node": "proj:github.com/you/myproj",
        "window": "weekly",
        "limit": { "usd": 200.0 },
        "note": null,
        "updated_at": "2026-12-01T09:12:44.103Z",
        "updated_on": "desktop"
      },
      "window_start": "2026-12-04T17:00:00Z",
      "window_end": "2026-12-11T17:00:00Z",
      "basis": "meter",
      "account": "acct:claude:00000000-0000-0000-0000-000000000000",
      "used_usd": 171.4,
      "used_percent": 23.8,
      "percent_source": "calibration",
      "fraction": 0.857,
      "state": "warn",
      "note": null
    }
  ],
  "warnings": [
    "proj:github.com/you/myproj is close to its weekly allocation: $171.40 of $200.00 (86%)"
  ]
}
```

- `state` is `ok` (under 80% of the limit), `warn` (80% or more), `over`
  (at or over the limit) or `unknown` (usage cannot be compared with the
  limit, for example a `--percent` limit before tracti has learned the
  account's cost-to-percent factor; `note` says why). With no allocations
  on the node or above it, `statuses` is empty and `state` is `ok`.
- `limit` is `{"usd": …}` or `{"percent": …}`. `fraction` is the used
  share of it (1.0 = at the limit), `null` when not comparable.
- `basis` says how the window was found: `meter` (the account's current
  plan window), `rolling` (no current reading: the last window length up
  to now) or `calendar` (`day` and `month`).
- `tracti check` exits 0 whatever the state; read `state` instead.

For example, a wrapper that refuses to start another run once the project
is over:

```sh
state=$(tracti check proj:github.com/you/myproj --json --no-pull | jq -r .state)
if [ "$state" = over ]; then
  echo "myproj is over its allocation; not starting" >&2
  exit 1
fi
```

The HTTP endpoint also takes `own_only=true` (only the node's own
allocations, not those above it) and `tz_offset_secs` (aligns `day` and
`month` windows to the caller's local calendar; the CLI sets it for you).
