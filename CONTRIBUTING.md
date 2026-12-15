# Contributing

Thanks for your interest in tracti. Bug reports, fixes, parser updates for
new tool versions and documentation improvements are all welcome. For a
larger change (a new provider, a new view, a change to the API or the sync
protocol), open an issue first so we can agree on the shape before you
write it.

## Development setup

tracti is Rust only. Install it with [rustup](https://rustup.rs).

- The root workspace (the CLI, TUI, server and every library crate) builds
  on stable Rust 1.90 or newer.
- `desktop/` is a separate Cargo workspace with its own pinned toolchain
  (`desktop/rust-toolchain.toml`, Rust 1.99); if rustup does not install it
  on first use, run `rustup toolchain install` inside `desktop/`. The root
  workspace excludes it, so you only
  need it when you touch the desktop app or a crate it uses.

```sh
cargo build
cargo run -q -- usage --since 24h                  # against your real logs
TRACTI_DB=/tmp/tracti-dev.db cargo run -q -- scan  # a throwaway database
```

Point `TRACTI_DB` (or `--db`) at a throwaway or copied database while you
work, so a bug cannot damage your real one.

## Checks

Every change must pass these in the root workspace (CI runs them on Linux
and macOS):

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test
```

If you change `desktop/` or anything it depends on (`tracti-view`,
`tracti-model`, `tracti-engine`, `tracti-sync`), run the same three in
`desktop/` as well, and look at the affected views with headless snapshots
([docs/dev/desktop.md](docs/dev/desktop.md)).

## Rules

[AGENTS.md](AGENTS.md) is the full list, written for coding agents and
humans alike; read it before your first change. In short:

- **Interfaces go through `TractiApi`.** The CLI, TUI, server and desktop
  never query the store. New data for an interface is a new API method
  (and its types in `tracti-model`) first.
- **Ingestion is idempotent.** Every record has a stable key; re-reading a
  file or re-pulling a peer must never double count. Changes to dedup logic
  come with a test.
- **Never store or log prompt or response text, or auth tokens.**
  Collectors extract metadata only, and tests assert secrets do not leak.
- **Parsers are evidence-based.** Before changing one, look at real files
  and record what you found in
  [docs/dev/data-sources.md](docs/dev/data-sources.md). Test fixtures are
  synthetic: never commit real transcript content, account ids or emails.
- **Prices** refresh from models.dev. [Regenerate and review the offline
  snapshot](docs/dev/architecture.md#pricing) in `pricing/*.toml` with its
  source and date. Omit unpublished rates so the fallback carries the
  `estimated` flag.
- **Migrations are append-only**: a schema change is a new entry in
  `MIGRATIONS` (`crates/tracti-store/src/schema.rs`); never edit an applied
  one.
- **Project resolution**: if you change how directories map to projects,
  bump `RESOLVER_VERSION` in `crates/tracti-engine/src/lib.rs`.

## Documentation

Keep the docs in step with behavior, in the same change:

- [README.md](README.md) and [docs/](docs/README.md) for anything a user
  sees: commands, flags, config keys, views.
- [docs/dev/](docs/dev/architecture.md) for design: architecture, data
  sources, UI, the desktop build.
- `crates/tracti/src/skill/guide.md` for any command agents should know
  about (a test checks that every command it names exists).

## Pull requests

- Keep each pull request small and focused on one change; split unrelated
  fixes and refactors into their own.
- Describe what changed and why, and how you tested it: which checks you
  ran, and for parser or UI changes, what you looked at (tool version,
  snapshot, terminal size).
- Make sure the checks above pass before asking for review.

## Security issues

Do not report vulnerabilities in public issues. See
[SECURITY.md](SECURITY.md) for how to report them privately.

## License

tracti is MIT licensed ([LICENSE](LICENSE)). By contributing, you agree
that your contributions are licensed under the same terms.
