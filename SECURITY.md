# Security

## Reporting a vulnerability

Please report vulnerabilities privately, through GitHub's private
vulnerability reporting: open
[a new security advisory](https://github.com/anthonylu23/tracti/security/advisories/new)
on `github.com/anthonylu23/tracti`. Do not open a public issue, pull request
or discussion for a vulnerability.

Include what you found, how to reproduce it, and what an attacker could do
with it. Never include real transcript content, prompts, responses or
tokens: synthetic examples are enough.

## Supported versions

tracti is pre-1.0 and built from source. Only the `main` branch is
supported; fixes land there and are not backported.

## What tracti touches

Useful context when judging whether something is in scope:

- **Agent logs.** tracti reads the logs that Claude Code, Codex and
  Antigravity write locally, read-only. It extracts metadata only (token
  counts, models, timestamps, sessions, projects); it never stores or logs
  prompt or response text.
- **OAuth logins.** To read plan meters, tracti reads Claude Code's and
  Codex's own OAuth credentials, read-only, and calls the providers' usage
  endpoints with them over HTTPS (no redirects, no proxy). Credentials are
  never written, refreshed, stored in tracti's database or logged; the
  tools own them. For Antigravity, tracti runs `agy usage --json` and never
  handles the login.
- **Its database.** A local SQLite file of usage metadata. It holds no
  prompts, responses or credentials.
- **`tracti serve`.** An optional, read-only HTTP API. By default it listens
  on the machine's Tailscale addresses and 127.0.0.1 (port 7878), and it
  refuses to start without explicit `--listen` addresses if Tailscale is
  not running. Loopback callers are trusted. Every other caller is
  identified with Tailscale WhoIs and must be a tailnet node owned by an
  allowed login: by default the login that owns the serving machine, or
  those given with `--allow-login`. Unknown addresses and tagged nodes
  without an owner are refused.
- **Sync.** Machines pull each other's usage over SSH, using your own SSH
  configuration and keys. The remote side runs `tracti sync export`, which
  sends usage metadata only.

A way to make tracti store or leak prompt text or credentials, to read data
through `tracti serve` without being an allowed caller, or to run commands
through sync is a vulnerability. Issues in Tailscale, SSH or the agent tools
themselves should go to those projects.
