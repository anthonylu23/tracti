# Desktop app: development

`tracti-desktop` shows tracti in a window. It is a second client of the same
`TractiApi` the CLI and TUI use, drawn with
[Rune](https://github.com/anomalyco/rune), a Rust GUI toolkit. macOS is the
target; it also builds and runs on Linux. Using the app (settings, keys) is
covered in [the user guide](../desktop.md); its look follows [ui.md](ui.md).

## Layout

```
desktop/                     a Cargo workspace of its own (Rune needs Rust 1.99)
  rust-toolchain.toml        pins that toolchain for this folder only
  Cargo.toml                 Rune at one git rev, and its [patch.crates-io]
  tracti-desktop/src/
    main.rs                  app spec, worker threads, keys, headless scenes
    backend.rs               flags; a local engine or a remote `tracti serve`
    settings.rs              the app's preferences (desktop.toml)
    state.rs                 app state; requests through tracti_view::worker
    theme.rs                 roles (ui.md tokens) from Rune's system theme
    ui/                      one module per view, widgets.rs for components
    tests.rs                 headless tests on a synthetic engine
crates/tracti-view/          what the TUI and desktop share: plan cards,
                             usage shares, compute readings, ranges,
                             formatting, the worker
scripts/bundle-mac.sh        tracti.app
```

The root workspace excludes `desktop/`, so `cargo build` and CI at the root
never compile Rune. `desktop/` depends on the root crates by path, so a
change to `tracti-view`, `tracti-model`, `tracti-engine` or `tracti-sync`
must also build and pass tests in `desktop/`.

## Build and run

```sh
cd desktop
cargo run --release                         # this machine's database
cargo run --release -- --remote desktop     # another machine's `tracti serve`
cargo run --release -- --db /tmp/copy.db --no-pull --no-poll
cargo run --locked --release -- --install  # Linux
cd ..
scripts/bundle-mac.sh                      # macOS, Tracti Dev
scripts/bundle-mac.sh --install            # macOS, install production app
```

Use `tracti-desktop --version` to check a package without opening the UI.
Both `--version` and `--install` run before the single-instance check.

Flags: `--remote HOST`, `--db PATH`, `--config PATH`, `--no-scan`,
`--no-pull`, `--no-poll`. Locally the app does what `tracti tui` does: scans
before each refresh, pulls peers and polls plan meters in the background
(`tracti_sync::background`), on a database connection of its own. A
second launch with the same identity brings the first forward. Closing the
window quits the app.

Cargo runs use `io.github.anthonylu23.tracti.dev` and `desktop-dev.toml`.
They share the normal usage database unless given `--db`. For CI,
`scripts/bundle-mac.sh --release` produces the production app in the build
tree. The `--install` script builds in a temporary directory and runs that
bundle's installer before cleaning up. Installed apps use
`io.github.anthonylu23.tracti` for the Mac bundle, Linux launcher and
Rune single-instance ID.

## Loading and refresh

Data is fetched once and kept. The first load asks for the current view in
the foreground and preloads every other view in one background request,
which the worker serves between foreground jobs (`Request.background`), so
switching views or going back to a range already seen shows stored data at
once and asks the worker nothing (`tracti_view::cache::Freshness`: each
panel is keyed by its question and a sync epoch, never by the clock).

New data arrives only by a sync: the timer (Settings → Refresh
automatically, default 1 min), the **Refresh** button or ⌘R, and live
events (a peer pulled, meters polled). A sync rescans the logs; when it
stored nothing the views keep their data, unless it is older than five
minutes (pace and "ago" move with the clock). Refresh also pulls every peer
and polls plan meters at once (`tracti_sync::background::SyncNow`) and reads
`Syncing…` until that pass is done. The TUI follows the same model.

Installed app preferences live in `desktop.toml` beside `config.toml`; data settings
(peers, meters) stay in `config.toml`. `--db` and headless runs never read
or write `desktop.toml`.

Settings › Machines asks the worker for `DiscoverPeers` (slot `Peers`) and
`ProbePeer` (slot `PeerProbe`), and adds or removes peers as edits
(`AddPeer`, `RemovePeer` on `Slot::Edit`, never coalesced). The config
file is the only state: the background loop reads `[[peers]]` again each
pass (`PeerSource::File`), and an add runs a pass at once. The `peers`
scene shows the section with synthetic candidates, so its snapshot needs
no tailnet or SSH.

## Headless snapshots and tests

Debug builds take Rune's tooling flags. Scenes (in `main.rs`) load data
synchronously, so a snapshot shows real numbers:

```sh
cd desktop && cargo build
./target/debug/tracti-desktop --db /tmp/copy.db --snap /tmp/ov.png \
    --scene overview --settle --size 1240x820
./target/debug/tracti-desktop --list-scenes
```

Snapshots need no display, so they work over SSH. Point `--db` at a copy:
the app migrates and scans the database it opens. `cargo test` in
`desktop/` runs the views on Rune's test runtime over an engine fed
synthetic logs (`src/tests.rs`).

The `compute` scene shows the resource cards and `machines` shows sync status,
usage and accounts. The `update` scene shows a synthetic newer release in the sidebar.
Interactive runs poll the [shared release checker](architecture.md#versions-and-releases)
on the regular UI tick. Settings persists `auto_update` in `desktop.toml`.
The desktop download worker stages the selected packages. The UI commits
them on a manual request or while auto-update is still enabled. A change
to `include_cli` or `channel` discards the pending result and triggers a
new check. Switching channels clears auto-update consent. Tracti saves
window placement and navigation before starting the new app, or in Rune's
quit hook for a background update followed by a normal quit.
`restart.rs` consumes that private file only for the expected version.
The macOS test in `tracti-release` signs disposable bundles and resolves a
Foundation bookmark across a source rebuild and a staged archive upgrade.
For a Dock smoke test, pin a test installation, exercise both paths, quit
and reopen from the original pin. Check that the app directory's inode and
the pinned path stayed put, the version changed, and only one icon appears.
Headless runs never fetch release metadata.

## Updating Rune

Rune is pinned to one commit of its `dev` branch. To move it:

1. Change `rev` on the `rune` line and on every `[patch.crates-io]` entry in
   `desktop/Cargo.toml` (they must match).
2. If Rune's `rust-toolchain.toml` moved, change `desktop/rust-toolchain.toml`
   and `rust-version` to match.
3. `cargo update -p rune` in `desktop/`, then build, `cargo test`, `cargo
   clippy --all-targets -- -D warnings`, and look at a few snapshots.
