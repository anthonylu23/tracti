# Configuration

`tracti` works without a config file. When you need one, it lives at
`~/.config/tracti/config.toml` (`$XDG_CONFIG_HOME/tracti/config.toml` if
that is set, the same path on macOS). `$TRACTI_CONFIG` or `--config PATH`
points to another file.

[config.example.toml](config.example.toml) is a complete, commented
example; copy what you need. Every section is optional, and unknown keys
are an error, so a typo is reported rather than ignored.

## Sections

| Section | What it does | More |
|---|---|---|
| `[machine]` | `name`: the name this machine's usage is recorded under (default: its Tailscale name, else its hostname) | [multi-machine.md](multi-machine.md) |
| `[privacy]` | `session_titles = false` stops title collection and hides stored titles from reads and sync exports | [privacy.md](privacy.md) |
| `[[rules]]` | Map directories to projects (below) | |
| `[accounts."<provider>:<id>"]` | `label`: a name for an account (ids from `tracti accounts`) | |
| `[pricing]` | Automatic model price updates and local overrides | [Pricing](#pricing) |
| `[[peers]]` | `ssh` (and optionally `command`): machines to pull usage from | [multi-machine.md](multi-machine.md) |
| `[meters]` | `claude`, `codex`, `antigravity`, `min_interval_secs`: plan-meter polling | [privacy.md](privacy.md#plan-usage-polling) |
| `[serve]` | `listen`, `allow_logins`: how `tracti serve` listens and who may call | [multi-machine.md](multi-machine.md#tracti-serve) |

`tracti peers add` / `rm` and the desktop app's Settings › Machines edit
`[[peers]]` for you, and leave the rest of the file (comments, order,
other sections) as you wrote it. The TUI and the desktop app read
`[[peers]]` again before each pull, so changes, by hand or not, apply
without a restart; `tracti serve` reads them once at start.

The desktop app keeps its own preferences in `desktop.toml` beside
`config.toml` (see [desktop.md](desktop.md#settings)).

## Pricing

```toml
[pricing]
auto_refresh = false
# file = "~/.config/tracti/pricing.toml"
```

Automatic [models.dev requests](privacy.md#model-prices) are on by default.
Use `auto_refresh = false` to keep the last downloaded prices and bundled
fallbacks without checking for updates. `tracti pricing --refresh` still
works. To skip checks for one command, pass `--no-poll`.

The optional `file` uses the format of [the bundled tables](../pricing).
Matching entries take precedence over downloaded and bundled prices.
Clients sharing a database use the override table from the most recent
writable open. Use the same configuration for each client.
Restart running apps and the server after changing these settings.
See [price coverage](usage.md#price-coverage) for how this affects past usage.

## `[[rules]]`: projects git can't resolve

Usage is attributed to the git repository the working directory is in (by
its remote). A directory outside any repository (a sandbox, a scratch
directory, a worktree deleted before tracti saw it) is its own project,
shown as its path; `tracti projects --unresolved` lists them. Rules map
them into a repository's project, and apply to past usage too:

```toml
[[rules]]
path = "~/src/myproj-wt-*"
project = "github.com/you/myproj"
name = "myproj"                    # optional display name

[[rules]]
path = "~/.local/share/myproj-sandbox"
project = "github.com/you/myproj"
```

- The first matching rule wins.
- `path` is a glob; `~/` expands to this machine's home; a pattern also
  matches everything below it.
- `project` is the project id: a normalized remote such as
  `github.com/owner/repo` (a `proj:` node id without its prefix).
- Changing rules re-attributes past usage on the next run.
- Rules also apply to directories pulled from peers, matched by path only.
  Since `~/` expands to *this* machine's home, use absolute paths or globs
  for directories on other machines.

## Data locations

| What | Where |
|---|---|
| Database | `~/.local/share/tracti/tracti.db` (`$XDG_DATA_HOME/tracti/tracti.db` if set; `$TRACTI_DB` or `--db PATH` override it) |
| Launch spool | `launches.jsonl`, next to the database, written by the session-start hook |
| Config | `~/.config/tracti/config.toml` (above) |

The database holds this machine's own usage plus whatever it pulled from
its peers. If you delete it, the next run rebuilds what it can from the
logs still on disk, the launch spool and the peers; history that only the
database held (logs the tools have since deleted, past plan-meter
readings) is lost.

The logs `tracti` reads are the tools' own: `~/.claude` (or
`$CLAUDE_CONFIG_DIR`), `~/.codex` (or `$CODEX_HOME`) and
`~/.gemini/antigravity-cli`.

## Environment variables

| Variable | Effect |
|---|---|
| `TRACTI_CONFIG` | Config file path |
| `TRACTI_DB` | Database path |
| `TRACTI_TAG` | Tags for a session, read by the session-start hook ([agents.md](agents.md)) |
| `TRACTI_DEBUG` | `1`: the hook prints one line on stderr when it fails |
| `TRACTI_NO_UPDATE_CHECK` | If set, disable TUI and desktop [update checks](privacy.md#update-checks) and desktop auto-update |
| `TRACTI_LOG` | Log filter for stderr diagnostics (e.g. `debug`, `tracti_sync=debug`; default `warn`) |
| `TRACTI_SSH` | The SSH program used to pull and check peers (default `ssh`) |
| `TRACTI_AGY` | Path of the `agy` binary polled for Antigravity's quota (default: `agy` on `PATH`, else `~/.local/bin/agy`) |
| `TRACTI_TAILSCALE` | Path of the `tailscale` CLI (machine name, `tracti serve` callers, finding peers) |
| `CLAUDE_CONFIG_DIR`, `CODEX_HOME` | Where Claude Code and Codex keep their logs and logins, as for those tools |
