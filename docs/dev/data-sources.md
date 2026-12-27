# Data sources

What each tool writes locally, and the facts the parsers rely on. These
formats are undocumented and change between tool versions: when a parser
breaks, look at real files and update this file with the new evidence.
Test fixtures are synthetic; never copy real transcript content into the
repository.

Verified on a Linux machine, 2026-12-05, against Claude Code 2.1.335 and
Codex CLI 0.172.0. An independent Python recomputation over the same logs
matched `tracti` exactly for Codex, and for Claude to within the lines
written between the two runs.

## Claude Code

Location: `~/.claude/projects/<encoded cwd>/<session>.jsonl`, subagents in
`…/<session>/subagents/agent-<agentId>.jsonl`. `$CLAUDE_CONFIG_DIR`
overrides `~/.claude`.

- Usage is on `type: "assistant"` lines: `message.usage` with
  `input_tokens` (uncached), `cache_read_input_tokens`,
  `cache_creation_input_tokens` and `cache_creation.{ephemeral_5m,
  ephemeral_1h}_input_tokens`, `output_tokens` (includes thinking),
  `output_tokens_details.thinking_tokens`,
  `server_tool_use.web_search_requests`.
- **One response is several lines** (one per content block) sharing
  `message.id` + `requestId`; about half of all usage lines are such copies.
  Early copies can carry all-zero placeholders, so merge by field-wise max.
  The same key can also appear in two files (resumed sessions).
- `message.model == "<synthetic>"`: local messages, skip.
- Lines carry `sessionId`, `cwd`, `gitBranch` (`HEAD` when detached),
  `timestamp`, `version`. Subagent lines add `isSidechain: true` and
  `agentId`; `sessionId` is the parent's.
- `session-owner`: `accountUuid`, `organizationUuid` per session.
  A metadata-only check on 2026-12-11 found usage in 404 of 412 files.
  237 of those usage files had no owner line. In this sample the first
  owner, when present, preceded usage and no file contained two distinct
  owners. Late owners and switches are synthetic ordering tests. Give
  requests before the first owner to that owner, then follow the owner in
  effect at each request. A sole login is weaker evidence.
- `cost-state`: `totalCostUSD` and per-model usage: Claude Code's own running
  estimate (kept as `reported_cost_usd` for cross-checks).
- `continued-in` (`continuedInSessionId`) and `derived-from`
  (`sessions[].id`, `via: "compact"`) link sessions.
- `ai-title` (`aiTitle`), `custom-title` (`customTitle`), `agent-name`
  (`agentName`).
- `api-request*` lines carry request shapes, not usage.
- Only lines containing one of a few markers are JSON-parsed, which makes a
  full scan of a gigabyte of transcripts take well under a second.

Account and plan:

- `~/.claude.json` → `oauthAccount.accountUuid`, `planDisplayName` (e.g.
  "Ultra"), `userRateLimitTier`.
- `~/.claude/.credentials.json` (Linux; Keychain on macOS) →
  `claudeAiOauth.subscriptionType` (e.g. `max`), `rateLimitTier` (e.g.
  `default_claude_max_5x`). The access token is used only to poll the
  plan-usage endpoint (below); it is never stored, logged or refreshed.

On 2026-12-11, the same Ultra display name appeared with different
internal multipliers on Linux and macOS. A profile name identifies the
plan when present. The raw tier remains available as metadata. Without
a display name, the derived name includes the multiplier.

## Codex CLI

Location: `~/.codex/sessions/YYYY/MM/DD/rollout-<ts>-<id>.jsonl` and
`~/.codex/archived_sessions/`. `$CODEX_HOME` overrides `~/.codex`.

**Finished rollouts are compressed** to `rollout-<ts>-<id>.jsonl.zst` (a
zstd frame, magic `28 b5 2f fd`) in the same directories, and the plain
file goes. Seen with Codex 0.177 on two Macs: 328 compressed and 1 live
plain rollout on one, 3,110 and 193 on the other, dated back to 2025, so
most history is compressed. The decompressed text is the same JSONL, with
an `ordinal` on every line, but without a final newline. A compressed file
is read whole each time it changes, from a fresh context, and its cursor is
its compressed size; keys (`response_id`, or the thread and `ordinal` for
fallback deltas) are the same as the plain file's, so a rollout read before
and after compression counts once.

Each line is `{timestamp, ordinal, type, payload}`.

- The **first** `session_meta` describes the file's own thread: `id`,
  `creator_account_id`, `cwd`, `cli_version`, `git.repository_url`,
  `parent_thread_id` / `forked_from_id`, `agent_path`, `agent_nickname`,
  `subagent_history_start_ordinal`.
- **Subagent rollouts copy the parent's history** (including the parent's
  `session_meta` as the second meta line) before
  `subagent_history_start_ordinal`. Copied lines must not be counted.
- `token_usage_record`: per-response usage with unique `response_id`,
  `thread_id`, `turn_id`. Their sum equals the final cumulative total in
  every rollout checked. **Primary source.**
- `event_msg` / `token_count`: cumulative `total_token_usage` (repeats when
  nothing changed) and `last_token_usage`; used only as a fallback for
  rollouts without records. Records are written before their turn's
  `token_count`.
- `token_count.rate_limits`: `plan_type`, `primary` / `secondary` windows
  with `used_percent`, `window_minutes` (300 = 5 hours, 10080 = weekly),
  `resets_at` (Unix seconds). Stored as plan meter readings.
- OpenAI semantics: `input_tokens` **includes** `cached_input_tokens`
  (normalized to disjoint buckets); `output_tokens` includes
  `reasoning_output_tokens`; `cache_write_input_tokens` exists (0 so far).
- `turn_context`: `turn_id`, `model`, `cwd`. On 2026-12-17 a compressed
  rollout from Codex 0.164.0-alpha.11.1 showed a usage record **40 ms
  before** its matching turn context. Match on the turn ID across scans.
  The collector retains up to 256 unresolved records per file. Within a
  scan it fills in the model in place. Across scans it emits a correction
  with the original response key, timestamp and token counts.
- A 0.154.0 rollout inspected on the same date had
  `session_meta.model_provider = "openrouter"` and the full model ID
  `z-ai/glm-5.3` in the turn context. The model ID survives sync.
- `~/.codex/session_index.jsonl`: `{id, thread_name, updated_at}`: titles.

Account and plan: `~/.codex/auth.json` → `tokens.account_id` (equals
`creator_account_id`) and the `id_token` JWT claim
`https://api.openai.com/auth.chatgpt_plan_type` (e.g. `plus`). The JWT
payload is decoded without verification, only for the label.

## Model prices

Checked the [models.dev v2 schema](https://github.com/anomalyco/models.dev/blob/dev/packages/core/src/schema-v2.ts)
on 2026-12-12 and refreshed the public [Anthropic](https://models.dev/experimental/v2.0/providers/anthropic.json),
[OpenAI](https://models.dev/experimental/v2.0/providers/openai.json),
[Google](https://models.dev/experimental/v2.0/providers/google.json) and
[OpenRouter](https://models.dev/experimental/v2.0/providers/openrouter.json)
provider documents on 2026-12-17. Checked on 2026-12-21: each response has
an `ETag`, and a request with a matching `If-None-Match` gets an empty 304.
The endpoint is experimental. A change in format can leave Tracti using
its previously accepted prices.

- Checked OpenRouter on 2026-12-17 against
  [GLM 5.3](https://openrouter.ai/z-ai/glm-5.3). Accept only exact
  `vendor/model` IDs from this catalog. The other catalogs accept no slash.
- For retired models absent from OpenAI's catalog, checked standard input,
  cache-read and output rates on 2026-12-17 against OpenAI's pages for
  [GPT-5](https://developers.openai.com/api/docs/models/gpt-5),
  [GPT-5-Codex](https://developers.openai.com/api/docs/models/gpt-5-codex),
  [GPT-5.1-Codex](https://developers.openai.com/api/docs/models/gpt-5.1-codex),
  [GPT-5.1-Codex-Max](https://developers.openai.com/api/docs/models/gpt-5.1-codex-max)
  and [GPT-5.2-Codex](https://developers.openai.com/api/docs/models/gpt-5.2-codex).
- Check the provider ID, model key and model ID. Read `type = "chat"`
  and standard `cost.text` prices only. `input.price`, `input.cache.read`
  and `output.price` are USD per million tokens. No regional, priority or
  batch multipliers apply to the standard estimate.
- `input.cache.write` can be a flat price or a map by retention time.
  Map Anthropic's `5m` and `1h` and OpenAI's `30m` and `12h` to short
  and long writes respectively. A single flat price supplies the short
  rate only. Google cache storage is a time-based fee and is excluded.
  `cost.web_search.price` is USD per thousand searches.
- A `when.context.gt` override applies strictly above the stated prompt
  size. Observed breakpoints include 100,000 for Haiku 5.5, 272,000
  for GPT-6.3 Astra and 200,000 for Gemini 3.1 Pro Preview. Google also publishes
  future `when.date.gte` changes for non-batch requests. Use the latest
  applicable date as of the refresh in UTC. See [pricing](architecture.md#pricing) for how
  updates, fallback prices and user overrides interact.

## Plan-usage endpoints (polled)

Both providers expose the numbers behind their own usage displays at
undocumented endpoints; `tracti` polls them with the login the tool already
has (`tracti-collect/src/plan_meters/`). Observed on 2026-12-06.

Rules for both:

- **Never refresh or write tokens.** Claude Code and Codex own their
  logins; using a refresh token would rotate it and log the tool out. An
  expired access token is not sent (code `token-expired`); the tool
  refreshes it the next time it runs. Credential files are opened
  read-only.
- Tokens are never logged, stored or put in errors. Failures are fixed
  codes: `http-<status>`, `network`, `timeout`, `too-large`, `bad-json`,
  `bad-response`, `credentials`, `token-expired`.
- No redirects (the request carries a bearer token), no proxy, HTTPS only,
  5 s to connect, 20 s in all, 1 MiB body.
- A window with a non-finite or out-of-range percentage (outside 0–1000;
  clamped to 100), an unparseable reset, or a reset outside
  (now, now + window + 1 h] is skipped, never stored as a guess.
- Polled only when the newest reading of the account (any machine, any
  source, including `codex_log`) is older than `[meters]
  min_interval_secs` (300). Failures back off from that interval, doubling
  up to 15 minutes, honoring `Retry-After` (seconds, capped); state in the
  local `meter_polls` table.

### Claude: `GET https://api.anthropic.com/api/oauth/usage`

Headers: `Authorization: Bearer <claudeAiOauth.accessToken>`,
`anthropic-beta: oauth-2025-04-20`, `User-Agent: tracti/<version>`. The
login is `~/.claude/.credentials.json` (`claudeAiOauth`: `accessToken`,
`accountUuid`, `expiresAt` in ms, `subscriptionType`, `rateLimitTier`). On
macOS it is in the Keychain: no file, no polling on that machine.
`accountUuid` is the account id `tracti accounts` shows.

Response (many keys; only these are used):

- `five_hour`, `seven_day`: `{utilization, utilization_precise,
  resets_at (RFC 3339), …}` or `null`. `null` means the plan has no such
  limit (e.g. no 5-hour limit): nothing is stored. → window 300 / 10080,
  scope `""`, `utilization_precise` preferred.
- `limits[]`: `{kind, group, percent, percent_precise, severity,
  resets_at, scope, is_active}`. `kind: weekly_scoped` with
  `scope.model.display_name` (e.g. a model family name) → scope
  `model:<display_name>`. `kind: weekly_all` repeats `seven_day` (used
  only if `seven_day` is missing). Other kinds are ignored.
- `seven_day_opus`, `seven_day_sonnet` (older per-model windows, `null`
  now) → `model:opus`, `model:sonnet` when present.
- `seven_day_breakdown`: `{as_of, window_started_at, rows: [{key,
  display_name, percent, percent_of_limit}]}` with keys `claude_code`,
  `chat`, `cowork`, `other`. `percent` is the share of what was used;
  `percent_of_limit` the share of the whole limit → scope
  `surface:<key>` with `percent_of_limit`, reset = `seven_day.resets_at`.
- Not used: `weekly_scoped_shares`, `extra_usage`, `spend`, the many other
  (null) codename windows.

Readings: source `claude_oauth_usage`, plan = the account's plan as
`tracti accounts` shows it, else from `subscriptionType`/`rateLimitTier`.

### Codex: `GET https://chatgpt.com/backend-api/wham/usage`

Headers: `Authorization: Bearer <tokens.access_token>`,
`ChatGPT-Account-Id: <tokens.account_id>`, `Accept: application/json`.
The login is `$CODEX_HOME/auth.json` (`tokens`: `access_token`,
`account_id`, `id_token`, `refresh_token`); an API-key login has no
`tokens` and is not polled. The access token is a JWT: only its `exp`
claim is read, to skip a call that would fail.

Response: `{user_id, account_id, email, plan_type, rate_limit: {allowed,
limit_reached, primary_window, secondary_window}, code_review_rate_limit,
additional_rate_limits, model_usage, credits, spend_control, …}`. A window
is `{used_percent, limit_window_seconds (18000 / 604800),
reset_after_seconds, reset_at (Unix s)}`. → window
`limit_window_seconds / 60`, scope `""`; reset from `reset_at`, else now +
`reset_after_seconds`. `limit_reached: true` or `allowed: false` marks
the fullest window 100%. `email` and the rest are not read.
`code_review_rate_limit` and `additional_rate_limits` were `null`.

Readings: source `codex_api`, plan = `plan_type` (as in `codex_log`).
When the field is absent, leave the reading unlabelled. Older databases
may contain a login fallback in this field. It cannot be distinguished
from an explicit response retroactively.

On 2026-12-11, Codex session metadata showed `prolite` with a single
10080-minute primary window. The previous `plus` readings had both 300
and 10080 minutes. A zero weekly reading still labelled `plus` preceded
the first `prolite` API reading by seven seconds. The idle reset rule
below applies. A change in `plan_type` clears the per-file window dedup
state even if usage and reset values have stayed the same. Window
durations are always read from observations.

**Idle windows.** Polling an idle account every ~5 minutes over a few hours
(2026-12-06): the 5-hour window reported `used_percent` 0 and `reset_at` =
the poll time + 18000 s on every poll, a new reset each time, until the
window started. `tracti` reads a 0% reading whose reset is a full window
away (within a 120 s tolerance) as a window that has not started: no reset
time, part of no window instance (`tracti_model::effective_reset_ms`).
Otherwise every idle poll would count as a window of its own.

## `SessionStart` hooks (Claude Code, Codex)

What `tracti hook session-start` relies on. Checked on 2026-12-06 against the
docs, Claude Code 2.1.335, Codex CLI 0.174.0 and the Codex source.

**Claude Code** ([hooks reference](https://code.claude.com/docs/en/hooks)):

- Config: `settings.json` → `hooks.SessionStart[]` groups, each with an
  optional `matcher` (on `source`) and `hooks: [{type: "command", command,
  timeout}]`; `timeout` is in seconds. Commands run through a shell.
- stdin: `session_id`, `transcript_path`, `cwd`, `permission_mode`,
  `hook_event_name: "SessionStart"`, `source` (`startup`, `resume`,
  `clear`, `compact`; `fork` with `--fork-session`) and sometimes `model`.
- stdout: **plain text is added to Claude's context**. JSON
  `systemMessage` is "a warning message shown to the user" (in
  stream-json / Agent SDK output it arrives as an informational message).
- Other tools may install their own `SessionStart` groups, with or without
  a matcher; tracti appends its group after them and leaves theirs alone.

**Codex** ([hooks](https://developers.openai.com/codex/hooks), which
redirects to <https://learn.chatgpt.com/docs/hooks>):

- Config: `$CODEX_HOME/hooks.json` (default `~/.codex/hooks.json`), same
  shape as Claude's (`hooks.SessionStart[].hooks[]` with `type: "command"`,
  `command`, `timeout` in seconds, optional `statusMessage`; `matcher` is a
  regex on `source`). Hooks are on by default (`[features] hooks = false`
  turns them off; `codex_hooks` is a deprecated alias).
- stdin: `session_id`, `transcript_path`, `cwd`, `hook_event_name`,
  `model`, `permission_mode`, and `source` (`startup`, `resume`, `clear`,
  `compact`, `fork`).
- stdout: plain text and `hookSpecificOutput.additionalContext` are added
  as developer context (the model sees them). `systemMessage` is "surfaced
  as a warning in the UI or event stream"; in the source
  (`codex-rs/hooks/src/events/session_start.rs`,
  `codex-rs/core/src/hook_runtime.rs`) it becomes a `Warning` entry sent as
  an `EventMsg::Warning` UI event, and only `Context` entries are recorded
  for the model. Stdout that looks like JSON but does not parse is an error.
- Trust: "new or changed hooks are marked for review and skipped until
  trusted" (`/hooks` in the CLI). Trust is recorded in `config.toml` as
  `[hooks.state."<hooks.json path>:session_start:<group>:<handler>"]
  trusted_hash = "sha256:…"`, keyed by position (observed, not
  documented): inserting a group before another tool's would move that
  tool's key and drop its trust, so tracti appends.

## Antigravity CLI

Observed on a Linux machine, 2026-12-06, with `agy` (models
`gemini-4-neon` and `gemini-4-carbon`); Claude models through agy and the
life of a generation step observed 2026-12-09.

Location: `~/.gemini/antigravity-cli/`. Everything is SQLite in WAL mode,
so new rows land in `<db>-wal` until a checkpoint: the scanner watches the
database and its WAL together, and opens both read-only.

**`conversations/<cascade id>.db`**, one per conversation. Blobs are
protobuf without a published schema; field numbers below were read off the
wire format and cross-checked across every conversation.
- `trajectory_meta`: one row, `cascade_id` = the file name (session id).
- `trajectory_metadata_blob` (`id = 'main'`): field 1 (repeated) is a
  workspace, its field 1 a `file://` URI; field 2 is the creation
  `Timestamp` (1 seconds, 2 nanos). A conversation can list several
  workspaces, e.g. `~/.cache/uv` before the repository it works in, so the
  first workspace outside a `.cache` directory is the working directory.
- `steps`: `step_type = 15` rows are model generations. `metadata` field 1
  is the step's creation `Timestamp`, field 9 the usage message:
  1 model enum (`1532` = Neon High, `1533` Neon Medium, `1535` Neon XHigh,
  `1427` Carbon), 2 uncached input tokens, 3 output tokens (= 9 + 10),
  5 cached input tokens (absent when zero), 6 always 24, 7 response id
  (unique), 8 a `sessionID` label pair, 9 thinking tokens, 10 response
  tokens. Input (2) and cached input (5) are disjoint: a follow-up turn
  shows `2 = 2253, 5 = 12687` after a first turn of `2 = 12954`.
  `status` 3 is done; one generation with status 8 had no usage (failed),
  one with status 6 had usage. **Status 8 is also transient**: polling a
  conversation every 10 ms while `agy -p` ran, the generation step appeared
  as status 8 with no usage message (metadata fields 1, 3, 6, 11, 12, 20,
  26, 35) and 70 ms later was status 3 with usage (adding 7, 8, 9, 32); no
  0–2 state was seen. A scan landing in that window cannot tell it from a
  failure, so the parser re-reads every generation without usage and a
  final status (3, 6) on each pass. Before that fix, about 8% of
  generations on one machine (179 of 2,126) had been read at status 8 and
  dropped.
- `gen_metadata`: one row per generation attempt; field 1.4 repeats the
  usage message, field 1.19 the model id (`gemini-4-neon`), 1.21 a display
  name (`Gemini 4 Neon (High)`), 1.20 key/value pairs (`cascade_id`,
  `used_claude`, …). Rows that never got usage carry only field 1.4.1.
  Joined to steps by response id; usage per response matched exactly.
  A 2026-12-11 metadata check matched all 2,297 generation steps with
  response IDs in 69 conversations to model names. Each also had a numeric
  enum. The delayed model case is a synthetic test of scanning between
  writes. Keep unresolved steps eligible for a later metadata match.
- Claude through agy (three conversations, 2026-12-09): model id
  `claude-opus-5-5-high`, display name `Claude Opus 5.5 (High)`: unlike
  Gemini's, the id carries the effort level. Enum `1402`; 1.20 has
  `used_claude`, `used_non_gemini_model` = `true` and `model_enum` =
  `MODEL_PLACEHOLDER_M402`. Response ids look like `req_vrtx_…` (unique);
  usage fields 11 and 12 repeat the response id, 6 is 26, and there is no
  thinking field (9) and no cache-write count: 3 = 10, with 2 and 5 as for
  Gemini. Priced at Anthropic's list price (`priced_from` in
  `pricing/google.toml`).
- `parent_references`, `executor_metadata`, `battle_mode_infos` were empty
  everywhere.

**`conversation_summaries.db`**, table `conversation_summaries`: per
conversation `title`, `preview` (prompt text: never read),
`workspace_uris` (JSON array of URIs), `agent_name`,
`parent_conversation_id`, `nesting_depth`, `status`, times. No subagent
conversations were seen (`parent_conversation_id` always empty); the parser
maps a non-empty parent to a subagent session.

**Account and plan**: no state file names the account or plan
(`settings.json`, `jetski_state.pbtxt` hold UI state). The CLI's own logs
(`log/cli-<YYYYMMDD_HHMMSS>.log`, one per run; `cli.log` links the newest)
record the signed-in Google account on each run:
`server_oauth.go:221] applyAuthResult: email=<email>, authMethod=consumer,
quotaProject=` (seen 2026-12-07; earlier lines of the same run may say "You
are not logged into Antigravity" before the login is applied). The account
id is `g-` and the first 16 hex digits of the SHA-256 of the trimmed,
lowercased email (`account_from_log`): stable across machines, and the
email is never stored. Scans take it from the newest five logs
(`detect_antigravity`, source `agy_log`); with one account per machine,
usage recorded without one is assigned to it like any provider's. No plan
name is known. The status line (`settings.json` → `statusLine.command`)
also receives quota, but tracti stays out of the agents' UIs.

**Quota: `agy usage --json`** (agy 1.5.25, 2026-12-07). A headless
subcommand ("Show account quota usage"): no prompt is sent (`num_turns` 0,
token counts 0), about 1.4 s. tracti runs it as
`agy --log-file <private temp dir>/agy.log usage --json` (stdin and stderr
null, stdout ≤ 1 MiB, killed after 20 s): `--log-file` keeps the run out of
agy's `log/` folder (its file count was unchanged by a test run) and gives
tracti the run's own sign-in line, after which the directory is deleted.
The binary is `$TRACTI_AGY`, else `agy` on `PATH`, else `~/.local/bin/agy`;
without one, or without `~/.gemini/antigravity-cli`, nothing is polled.
Shape:

- `status`: `SUCCESS` (anything else → code `credentials`).
- `command.data.groups[]`: `name` ("Gemini Models", "Claude and GPT
  models"), `description` (the models in the group), `buckets[]`: `id`
  (`gemini-weekly`, `gemini-5h`, `3p-weekly`, `3p-5h`), `name`, `window`
  (`weekly`, `5h`), `remaining_fraction` (0–1), `reset_time` (RFC 3339).
  agy's description: models in a group share a weekly and a 5-hour limit,
  and quota is consumed in proportion to the cost of the tokens.
- → source `agy_usage`, window 10080 / 300, used `(1 - remaining) × 100`;
  the scope is the id's group: `gemini` → `""` (the plan's own windows),
  others `group:<prefix>` (`group:3p`). `plan` is empty. The cards
  name both groups (`Gemini 5h`, `Claude/GPT weekly`).
- Idle window: 100% remaining and `reset_time` = now + the window,
  moving with every call, as Codex's do (read as not started). A group
  never used: `reset_time` = `1970-01-01T00:00:00Z` → no reset.
- Failure codes: `not-found`, `timeout`, `exit-<n>`, `too-large`,
  `bad-json`, `bad-response`, `credentials`, `io`; agy's stderr is never
  read. A signed-out answer has not been observed.

## System resources

What `tracti_collect::system` reads, checked on two Linux desktops (a Ryzen 9
9950X3D with an RTX 5080 and the CPU's Radeon iGPU; a Ryzen 7 5800X with an
RTX 3060 Ti) and an M3 Pro MacBook (macOS), 2026-12-10. Every source is
best-effort: one that is missing or fails leaves its fields empty.

- **CPU, memory, swap, load, uptime, disk**: `sysinfo` 0.37. CPU use is
  the average over all cores since the previous sample (the first sample
  waits `MINIMUM_CPU_UPDATE_INTERVAL`, 200 ms). The disk is the mount point
  that is the longest ancestor of the home directory (macOS: `/`, whose
  numbers match `/System/Volumes/Data`); used = total − available.
- **CPU temperature** (`sysinfo` component labels are `<hwmon name>
  <label>`): both Ryzen desktops report `k10temp Tctl` (plus `Tccd1`,
  `Tccd2` on the 9950X3D); `Tdie` is preferred when present (older Ryzens
  offset `Tctl`), then `zenpower`, then Intel's `coretemp Package id 0`,
  else its hottest `coretemp Core n`. Board sensors (`gigabyte_wmi`,
  `it8696`, `acpitz`) are ignored, and some read −55. The M3 Pro has no CPU
  sensor by name: `PMU tdie1`–`tdie10` (die, about 43–45 °C idle), `PMU
  tdev1`–`8`, `PMU tcal`, `gas gauge battery`, `NAND CH0 temp`; tracti uses
  the hottest `PMU tdie*`.
- **NVIDIA**: `nvidia-smi --query-gpu=name,utilization.gpu,memory.used,
  memory.total,temperature.gpu,power.draw --format=csv,noheader,nounits`,
  one line per GPU (`NVIDIA GeForce RTX 5080, 100, 11053, 16303, 61,
  247.35`); memory in MiB; `[N/A]` for a field the driver cannot read.
  Killed after 2 s; when it is not installed it is not tried again.
- **AMD** (Linux): `/sys/class/drm/card<N>/device/` with `vendor` `0x1002`
  (the NVIDIA card there is `0x10de` and has none of these files):
  `gpu_busy_percent`, `mem_info_vram_used` and `mem_info_vram_total` in
  bytes (the 9950X3D's iGPU: 2 GiB carve-out), and its `hwmon/*/`
  `temp1_input` (millidegrees, label `edge`) and `power1_input` (µW; no
  `power1_average` on this iGPU). The driver names no product: `AMD
  Radeon`.
- **Apple**: `ioreg -r -d 1 -c IOAccelerator` (no privileges): an
  `AGXAccelerator…` entry with `"model" = "Apple M3 Pro"` and
  `"PerformanceStatistics" = {… "Device Utilization %"=22, … "In use
  system memory"=1442070528 …}` (also `Renderer`/`Tiler Utilization %`,
  `Alloc system memory`). Shared memory: no total, and no GPU temperature
  of its own.


## Linux jobs worker

Checked on Linux with the local Docker CLI and test-owned BusyBox containers
on 2026-12-20. These observations stay on the jobs side of the API.

- `docker info --format '{{json .}}'` supplies `OSType`, `NCPU`, `MemoryLimit`,
  `SwapLimit`, `CpuCfsQuota`, `CPUShares`, `PidsLimit` and `Runtimes` keys.
  The default runtime on this host was runc. No NVIDIA runtime was listed.
- `docker ps --all --no-trunc` with both owner label filters formats
  `.ID` and the two `.Label` results as one JSON array per container.
  `docker container inspect --format` selects `.Id`, `.Name`,
  `.Config.Labels`, `.State` and `.Mounts`. The relevant mount fields are
  `Type`, `Source`, `Destination` and `RW`. State fields are `Status`, `Pid`,
  `StartedAt`, `FinishedAt`, `ExitCode` and `OOMKilled`. Year 1 means an unset
  timestamp. Create, start and rm print the full id. Stop is confirmed by
  inspecting the retained exit. Non-following `docker logs` returns the
  retained payload on stdout and stderr.
- On this host a direct `docker container inspect --format` for a unique,
  absent test name exited 1 and printed `Error response from daemon: No such container: <name>`.
  Cleanup accepts only that status and exact message for the queried operand
  after trimming whitespace. Other errors leave absence unconfirmed.
- The 64 MiB BusyBox memory-limit test exited 137. A prior run on
  this host lacked the inspect flag for this case. The repeat on
  2026-12-20 had both a positive flag and an `oom` event in Docker history.
  The test queried `docker events` with container type, exact full container
  id, event and time filters. Formatting `{{.Action}} {{.Actor.ID}}` returned
  `oom` and the same full id. A separate intentional SIGKILL also exited
  137 and supplied no positive OOM evidence. Keep the result unknown
  without a positive flag or matching event.
- `/proc/meminfo` supplies `MemAvailable` in KiB. `/proc/pressure/memory`
  supplies `full avg10` as a percent. The pid's `0::` entry in
  `/proc/<pid>/cgroup` locates cgroup v2 under `/sys/fs/cgroup`. Credit
  `memory.stat`'s `anon` bytes only when a path component matches the full
  container id or `docker-<id>.scope`.
- The worker requests NVIDIA UUID, total and free memory in MiB and name with
  `nvidia-smi --query-gpu=uuid,memory.total,memory.free,name` and busy UUIDs
  with `--query-compute-apps=gpu_uuid`, both CSV without headers or units.
  All compute processes are outside work in this CPU-only phase. These
  formats were exercised with synthetic responses only.
