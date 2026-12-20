# AGENTS.md

Guidance for coding agents (Claude Code, Codex, Antigravity, …) working on
`tracti`. Read [docs/dev/architecture.md](docs/dev/architecture.md) before changing
architecture, and [docs/dev/data-sources.md](docs/dev/data-sources.md) before
touching a parser.

## Commands

```sh
cargo build                                # debug build
cargo test                                 # all tests (unit + end-to-end in tracti-engine)
cargo clippy --all-targets -- -D warnings  # must be clean
cargo fmt --all                            # must be clean (CI checks)
cargo run -q -- usage --since 24h          # run against your real logs
TRACTI_DB=/tmp/tracti-dev.db cargo run -q -- scan  # use a throwaway database
```

The desktop app is a separate workspace (Rust 1.99, pinned by its
`rust-toolchain.toml`); run the same build, test, clippy and fmt commands
inside `desktop/` when you change it or anything it uses (`tracti-view`,
`tracti-model`, `tracti-engine`, `tracti-sync`). Look at its views with headless
snapshots ([docs/dev/desktop.md](docs/dev/desktop.md)), against a copy of a
database.

## Layout

```
crates/tracti-model    types + TractiApi and JobsApi traits (no I/O)
crates/tracti-jobs     compute queue, scheduler and fake worker (in-process only)
crates/tracti-collect  log discovery, incremental parsers, accounts, project resolution
crates/tracti-store    SQLite schema/migrations, ingestion, aggregation queries
crates/tracti-engine   Engine: scan, pricing, attribution; implements TractiApi locally
crates/tracti-sync     machine-to-machine sync: `tracti sync export`, pull over SSH, file watcher
crates/tracti-server   `tracti serve`: optional read-only HTTP API (axum, Tailscale WhoIs)
crates/tracti-client   HTTP TractiApi client (`tracti --remote`)
crates/tracti-view     presentation shared by the TUI and desktop (plan cards, shares, worker)
crates/tracti-tui      ratatui UI
crates/tracti          the binary (CLI); src/skill/guide.md is the agent skill's guide
desktop/               the desktop app (Rune), its own workspace and toolchain; docs/dev/desktop.md
pricing/*.toml         list prices, compiled in
assets/                the cactus icon: tracti.svg (master) and PNGs for the Mac bundle
docs/                  user guides; docs/dev/ has architecture, data sources, UI, desktop
```

## Rules

- **Usage interfaces go through `TractiApi`.** The CLI, TUI, server handlers and any
  future web UI never query the store directly. Need new data
  in an interface? Add a `TractiApi` method (and its types in `tracti-model`) first.
- **Job interfaces go through `JobsApi`.** Keep job state in the separate
  `jobs.db` and out of usage sync. See [docs/dev/jobs.md](docs/dev/jobs.md).
- **Agents use the CLI** through the `tracti` skill. A new or changed command
  that agents should know about goes in `crates/tracti/src/skill/guide.md`.
- **API types live in `tracti-model`** and derive `Serialize`, `Deserialize`
  and `JsonSchema`. `--json` output must be the API response unchanged.
- **Ingestion is idempotent.** Every record has a stable key; re-reading a
  file (`tracti scan --full`) or re-pulling a peer must never double count. Add a test when you touch
  dedup logic.
- **Parsers are incremental.** They consume only complete lines from a byte
  offset and carry state between passes in their per-file context.
- **Never store or log prompt/response text or auth tokens.** Collectors
  extract metadata only. Tests assert secrets don't leak; keep them.
- **Log formats are evidence-based.** Before changing a parser, look at real
  files and record what you found in `docs/dev/data-sources.md`. Test fixtures
  are synthetic: never copy real transcript content into the repo.
- **Prices change.** Edit `pricing/*.toml` (with source and date); stored
  usage is repriced automatically via the table fingerprint. Never invent a
  rate: omit an unpublished cache rate and let it fall back to the input
  rate with the `estimated` flag.
- **Schema changes** append to `MIGRATIONS` in `tracti-store/src/schema.rs`
  for usage or `tracti-jobs/src/store.rs` for jobs. Never edit an applied migration.
- If you change project-resolution behavior, bump `RESOLVER_VERSION` in
  `tracti-engine/src/lib.rs` so stored mappings are recomputed.
- Budgets/allocations are optional everywhere: "no limit" is the default.

## Conventions

- Rust 2024, `anyhow` in binaries/engine, `ApiError` at the API boundary.
- Timestamps are UTC (`chrono::DateTime<Utc>`); stored as Unix ms.
- Token buckets are disjoint (`input` is uncached input). Normalize provider
  semantics in the collector, not later.
- Keep docs in step with behavior: README and `docs/` for usage, `docs/dev/`
  for design; update both with behavior.
