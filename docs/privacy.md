# Privacy

`tracti` reads the logs your agents already write, and keeps only the
metadata needed to count and attribute usage. Usage data stays on your
machines. The apps can also check GitHub for updates, download model
prices from models.dev and poll providers for plan usage.

## What is stored

Per request and session: token counts, ids (request, session, account),
timestamps, models, the working directory and its project (git remote) and
branch, and session titles. Session titles (Claude's AI titles, Codex
thread names) can be derived from prompts. Set `privacy.session_titles = false`
in the config and restart any running clients and server. This stops collection
of new titles from local logs and incoming sync batches. Existing titles are
hidden in lists, details, tree labels and outgoing sync batches, including a
full export. The setting leaves previously stored titles on disk. They can
appear again if you re-enable titles. Set the preference on each machine
that holds a copy, including the server used by remote clients.

Per account: its id and the plan name. Antigravity's account is a hash of
the signed-in Google login (`g-…`); the email itself is never stored.

Plan-meter readings: the percentage used and the reset time of each
window.

Machine resources: CPU, memory, swap and disk use, load, uptime, CPU and
GPU temperatures, GPU use and memory, and the CPU and GPU model names.
No process list, command lines or serial numbers. History is kept for 24
hours.

## What is never stored

- **Prompts and responses.** Collectors extract metadata only and never
  read message text into the database.
- **Auth tokens.** `tracti` reads the tools' logins only to call their
  usage endpoints. It never copies, logs, refreshes or stores them.

The test suite checks that secrets in synthetic logs and credentials do not
reach the database.

## Update checks

By default the TUI and desktop app request
`https://api.github.com/repos/anthonylu23/tracti/releases/latest` at launch,
every six hours and after sleep, including in remote mode. Development
uses `https://api.github.com/repos/anthonylu23/tracti/releases/tags/development`.
Desktop Settings also offers an on-demand check. GitHub sees the requesting IP address and
a `tracti` user agent. The request includes no credentials, installed
version, machine name or usage data. Version comparison happens locally.
Other commands and headless desktop runs skip checks.

For a manual or automatic in-app install, Tracti requests the selected
release's checksum file (`SHA256SUMS-v…` on Development) and the relevant
desktop or CLI archives from GitHub and its download service. With CLI updates selected, the desktop runs
the supported local CLI with `--version`. The CLI path and version stay
on the machine. The archive name identifies the release, OS and CPU architecture.
Auto-update defaults to off and is stored locally in `desktop.toml`.
Before restarting or quitting after a desktop update, Tracti writes window placement,
navigation preferences and Explore filter IDs to `desktop.restart.toml`
beside the settings file. The next regular launch consumes it once.
This file excludes unsaved editor contents and is never sent to GitHub.

Set `TRACTI_NO_UPDATE_CHECK=1` to disable release checks and downloads,
including manual checks. Passing `--no-poll` also disables automatic
model-price and plan-usage polls.

## Model prices

Local usage reads and `tracti pricing` can fetch the public Anthropic,
OpenAI, Google and OpenRouter catalogs from
`https://models.dev/experimental/v2.0/providers/{anthropic,openai,google,openrouter}.json`.
The TUI, desktop app and server check in the background. Each provider
is due once an hour, or after 15 minutes following a failure. The requests
are independent of which providers or models you use. The service sees
your IP address, a `tracti` user agent and the version tag (ETag) it sent
with the catalog downloaded earlier that day, if any. No account, model
selection, credentials or usage data are sent. The local database keeps parsed
price tables including active overrides, refresh timestamps and error
codes. Peer exports exclude the catalog.

Set [`pricing.auto_refresh = false`](configuration.md#pricing) to disable
automatic requests or pass `--no-poll` for one run. `tracti pricing --refresh`
explicitly requests an update. Remote clients read the server's prices.
Hooks and sync exports never fetch prices.

## Plan-usage polling

By default, read commands, the TUI and the desktop app poll the providers'
plan-usage endpoints with the logins the tools already have, when the
newest reading of an account (from any of your machines) is more than
5 minutes old:

| Provider | What is called | Login used |
|---|---|---|
| Claude | `GET https://api.anthropic.com/api/oauth/usage` | Claude Code's OAuth login (`~/.claude/.credentials.json`) |
| Codex | `GET https://chatgpt.com/backend-api/wham/usage` | The Codex CLI's ChatGPT login (`~/.codex/auth.json`) |
| Antigravity | runs `agy usage --json` locally | `agy`'s own login; no prompt is sent |

These calls are read-only. A login that is missing or expired is skipped;
`tracti` never refreshes it. On macOS Claude Code keeps its login in the
Keychain, which `tracti` does not read, so Claude is polled from Linux
machines only.

To turn polling off:

- for one command: `--no-poll`;
- for good, per provider, in `~/.config/tracti/config.toml`:

  ```toml
  [meters]
  claude = false
  codex = false
  antigravity = false
  # min_interval_secs = 300   # or poll less often
  ```

Without readings, plan meters, forecasts, misc estimates and `--percent`
allocations have nothing to work from; usage and costs from the logs are
unaffected.

## The session-start hook

The optional hook (see [agents.md](agents.md#hooks-who-launched-a-session))
reads only `session_id`, `source`, `cwd`, `transcript_path` and
`hook_event_name` from the JSON the tool sends, and stores only the first
two (the working directory is used for the allocation check, not stored).
From the environment it reads only a few named variables, such as
`TRACTI_TAG`, never the whole environment. Of other processes it
reads only program names (the kernel's `comm`, not the titles some
processes give themselves, such as sshd's, which name the user and
terminal), never their command lines or environments, which can contain
prompts. The spool file it writes,
`launches.jsonl`, is created private (`0600`).

## Between machines

Pulls run `tracti sync export` on your peers over your own SSH
connections; only metadata travels (accounts, usage
rows, session details, directory-to-project mappings, launches, plan-meter
readings, allocations and the peer's current resource sample). `tracti serve` is off unless you run it, and admits
only callers on the same machine or nodes owned by your Tailscale login
(see [multi-machine.md](multi-machine.md#tracti-serve)).
