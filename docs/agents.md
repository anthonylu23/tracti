# Agents: the skill and the hooks

`tracti` works with your agents in two ways, both optional: a **skill** that
lets them answer usage questions by running the CLI, and a
**session-start hook** that records who launched each session.

## The `tracti` skill

Agents answer usage questions ("how much of my weekly window is left?",
"what did this project cost today?") by running the CLI.
`tracti skill install` gives them a skill that says how:

```sh
tracti skill install      # Claude Code (~/.claude/skills), Codex (~/.agents/skills),
                          # Antigravity (~/.gemini/config/skills), where each is set up
tracti skill status       # where it is installed
tracti skill guide        # what the agent reads: commands, node ids, rules
tracti skill uninstall
```

The installed `SKILL.md` is a stub that tells the agent to run
`tracti skill guide`, so the instructions always match the installed
`tracti`. The guide has agents read with `--json`, and ask you before
`tracti alloc set` or `tracti alloc rm`, the only commands that change
anything. Install never overwrites a `tracti` skill it did not write.

## Hooks: who launched a session

```sh
tracti hooks install --dry-run   # show the diff of each file, write nothing
tracti hooks install             # Claude Code + Codex SessionStart hooks
tracti hooks status              # what is installed where; when the hook last ran
tracti hooks uninstall           # remove tracti's hooks
```

`install` adds a `SessionStart` hook running `tracti hook session-start` to
Claude Code (`~/.claude/settings.json`) and Codex (`~/.codex/hooks.json`).
It does not touch the status line.

- Hooks run the absolute path of the `tracti` that installed them
  (`--tracti PATH` picks another), since agents started from a GUI or a
  terminal multiplexer may not have `~/.cargo/bin` on `PATH`.
- Every other hook, key and key order is kept; each file is backed up
  (`<file>.tracti-backup-<time>`) and replaced atomically; installing twice
  changes nothing; `uninstall` removes only tracti's hooks.
- A tool whose directory does not exist is skipped.
- **Codex runs a new hook only after you trust it once**: start Codex and
  review it with `/hooks`.

### What the hook records

At each session start (also resume, clear, compact and fork) the hook
appends one line to `launches.jsonl` next to the database, without opening
the database: the session id, the start reason, the `TRACTI_TAG` tags and
the **program names** of the launching processes, nearest first (for
example `["zsh", "tmux", "systemd"]`). The next scan ingests the file.

Tags let you group and limit usage by anything you launch sessions with:

```sh
TRACTI_TAG=team/lane-3,exp claude
TRACTI_TAG="nightly" codex
```

See [usage.md](usage.md#tags) for how tags are counted, filtered and
given allocations.

If the session's project or account is at 80% or over an allocation, the
hook shows you one line such as
`tracti: project app is over its weekly limit ($52.10/$50.00)` as a
`systemMessage`, which both tools show to the user and never add to the
model's context.

The hook never fails a session: on any problem it exits 0 silently
(`TRACTI_DEBUG=1` prints one line on stderr). It takes about 10–50 ms.
[privacy.md](privacy.md#the-session-start-hook) lists exactly what it reads.
