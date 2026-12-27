# Using tracti from an agent

`tracti` tracks Claude Code, Codex and Antigravity usage across the user's
machines: tokens, API-equivalent cost, plan windows (5-hour / weekly),
forecasts and optional allocations. Answer questions about usage, cost,
plan limits and budgets by running `tracti` commands. This guide matches the
installed `tracti` version.

## Rules

- Add `--json` when you need to read numbers; the output is the API
  response unchanged (types: `tracti schema`). Show the user the plain-text
  output, or a summary of it.
- Usage commands below only read, except `tracti alloc set` and `tracti alloc rm`,
  which change allocations on every machine, and `tracti peers add` and
  `tracti peers rm`, which edit the config's machines. Ask the user before
  running them, and say exactly what you will set.
- Usage reads scan local logs, pull other machines and refresh stale plan
  meters and model prices. This can take a few seconds. Add
  `--no-pull` (or `--no-scan`, `--no-poll`) when the answer may be a
  little stale.
- Do not run `tracti tui`, `tracti serve`, `tracti pull` in a loop, `tracti hooks …`,
  `tracti skill install|uninstall` or `tracti sync …`: they are interactive,
  long-running or change the user's setup.
- Costs are API-equivalent list prices, not what a subscription bills.
  Say "API-equivalent" when you quote them. Price changes apply to past
  usage too. Check `unpriced_requests` and `estimated_requests` in
  `tracti usage --since all -b provider,model --json` for coverage.

## Compute jobs (Linux)

Remote execution is new. The pinned TLS listener was reviewed
independently and has run once between two real machines, with the
worker reached through Tailscale SSH. OpenSSH forced-command
confinement and off-network workers are untested on real machines.

The local CLI can open the queue directly. A jobs URL must use HTTPS,
including on loopback. The owner sets `listen` under `[orchestrator]`
in `jobs.toml` (default port 7879 per address) and runs `tracti jobs token`
there before starting `serve`. The usage port has no job routes.
`tracti jobs remote add https://HOST:7879` reads the complete private
registration line from stdin. Never put it in arguments, chat or logs.
Report a failed TLS check to the owner. Verify any replacement independently
before registering again. `allow_unverified` cannot bypass the pin.

Run `tracti jobs nodes --json`. If nodes are enrolled, use the configured
queue instead of ad hoc SSH and tmux. If it fails, report the error.
A node's `probe.observed_at` marks the scheduler's last successful
inventory. `tracti jobs nodes probe --json` checks every enrolled node
live and takes no node name. Read `probe.diagnostic` on failure.
When `probe.tailscale_ssh` is true, the
tailnet's SSH rules govern access. The dedicated key and the forced
command in `authorized_keys` do not apply. The login shell finds `tracti`
on `PATH` and the agent uses the default paths. A short name may resolve
outside the tailnet. Use a verified full name with a matching host key.
Never put secrets in a job file.

Run `tracti jobs plan -f job.yaml --json` first. Check the inputs, resources
and eligible nodes. Use `--node NAME` to query only that worker. A busy
or unreachable worker can appear as `unreachable` in `excluded` while
other workers remain eligible. Then use `tracti jobs submit -f job.yaml --json` and the
returned ID with `tracti jobs wait ID --json`, `tracti jobs logs ID --json`
(base64 chunks) and `tracti jobs fetch ID --to DIR --json`.
`wait` and `logs --follow` retry temporary outages. If monitoring ends
with status 75, the job may still be running. A container can also exit
75. Check for the final job detail from `wait --json` or use
`tracti jobs show ID --json` before taking action.
If `run --local` reports an incomplete log after a failed or interrupted
final read, it still returns the job's status and, with `--json`, its detail.
Read the retained log on the same machine without `--remote`. If
`[client] orchestrator` is set, `logs` uses that remote queue. Point
`TRACTI_JOBS_CONFIG` at a copy of `jobs.toml` without that setting
when running `tracti jobs logs ID --json`. Keep the local worker and
orchestrator settings in the copy.
If `logs --follow` reports rotation on stderr, the retained log starts
again at zero. Output can repeat or be missing.
Report a literal secret refusal as withheld data. Fetch stops at a
refusal and can leave earlier verified files in place. A confirmed OOM
can fail a job even at exit zero, in which case `wait` returns 137.
Check consumption with `tracti jobs stats --since 7d --json`.

Ask the user before submitting at `high` priority, cancelling or removing
a job you did not submit, draining or resuming a node, or resolving a lost
attempt. A missing known-host entry cannot establish forced loss. Verify a
reported host-key change independently. Re-enrolling the same worker under
another name restores access to retained logs and outputs.

## Time ranges

Most reads take `--since 30m|24h|7d|2w|today|all` (default 7d), or
`--from YYYY-MM-DD [--to YYYY-MM-DD]` (local dates, `--to` exclusive).

## Node ids

Filters, `check` and allocations name nodes by typed id:

| Node | Id |
|---|---|
| account | `acct:<provider>:<id>` |
| project | `proj:github.com/owner/repo`, `proj:local:<machine>:/path` (repo without a remote), `proj:dir:<machine>:/path` (directory outside any repo), `proj:unassigned` (no directory known) |
| machine | `machine:<name>` |
| session | `sess:<provider>:<id>` |
| provider | `provider:claude`, `provider:codex`, `provider:antigravity` |
| model | `model:<id>` |
| tag | `tag:<t>` (also matches tags below it: `tag:team` ⊇ `team/lane-3`) |
| misc estimate | `misc:<provider>:<account>` (tree, check and allocations only) |
| Antigravity Claude/GPT misc | `misc:antigravity:group:3p:<account>` |

Ids appear in `--json` output (`tracti projects --json`, `tracti accounts --json`, …).

## Questions and commands

| Question | Command |
|---|---|
| How much did I use, where? | `tracti usage --since 7d -b provider,project` |
| …by model / machine / session / tag / branch | `tracti usage -b model` (any of `provider, account, machine, project, session, model, branch, tag`, comma separated) |
| …for one project or provider | `tracti usage -f proj:github.com/me/repo -b model` (`-f` repeatable) |
| …over time | `tracti usage --since 2w --bucket day` |
| Biggest sessions, with subagents rolled in | `tracti sessions --since 24h` |
| One session and its subagents | `tracti session sess:claude:<id>` |
| Account → project → session tree | `tracti tree --since 7d` |
| Projects | `tracti projects` (a git repo is a project; a directory outside any repo is its own `dir:` project; list those with `tracti projects --unresolved`) |
| Logins and plans | `tracti accounts` |
| Subscription changes | `tracti accounts --history` |
| How close am I to my plan limits? | `tracti meters` |
| When does each window reset? Any bonus (early) resets? | `tracti resets [--since 30d]` |
| Will I run out before the reset? | `tracti forecast` |
| Meter history | `tracti meters --history [--provider claude] --since 2d` |
| Plan use not explained by local logs (chat, cloud, other machines) | `tracti misc` |
| Cache hit ratio, savings, subagent share, model mix | `tracti efficiency --since 7d` |
| Is a project/tag/session over its allocation? | `tracti check <node>` |
| Allocations | `tracti alloc list` |
| Set an allocation (ask first) | `tracti alloc set <node> weekly --percent 20` or `--usd 50` (windows: `five_hour`, `weekly`, `day`, `month`) |
| Remove an allocation (ask first) | `tracti alloc rm <node> weekly` |
| Is the data fresh? Which machines report? | `tracti status`, `tracti machines` |
| Which machine is free / busy? CPU, memory, GPU, temperatures, disk | `tracti compute [--machine NAME] [--history]` (peers as of their last pull: check `seen`) |
| Rates, sources and refresh errors | `tracti pricing --json` (add `--no-poll` to inspect offline) |
| Check pricing by catalog, including both Codex feeds | `tracti pricing --json` (identify OpenAI and OpenRouter by `feed.url`) |
| Refresh local prices from models.dev now | `tracti pricing --refresh` (incompatible with `--remote` or `--no-poll`) |
| Which machines could this one pull from? Why can't it pull one? | `tracti peers` (tailnet nodes and `~/.ssh/config` hosts, each tried over SSH; a few seconds) or `tracti peers probe HOST` |
| Add or remove a machine (ask first) | `tracti peers add HOST` (refuses one that does not check out) / `tracti peers rm HOST` |

## Notes

- `tracti meters` reports current subscription windows. Use only these
  readings for quota decisions. Earlier plans are in `accounts --history`
  (JSON `plan_history`, oldest first). Times are first observations.

- Grouping by tag counts a request under each of its tags, so tag rows can
  add up to more than the total; the total row is correct.
- Antigravity's account is a hash of its Google login (`g-…`). Compare
  Gemini (`scope: ""`) and Claude/GPT (`scope: "group:3p"`) independently.
  A percentage limit checks each pool. Read all `statuses` from `check`.
  Combined five-hour and weekly dollar limits use rolling windows.
- `acct:<provider>:unknown` selects requests with no known owner. An amount
  edit preserves the allocation note. Pass `--note ""` only to clear it.
- A misc node is an estimate beside measured usage, never part of totals.
