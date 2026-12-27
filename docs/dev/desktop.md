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
    backend.rs               flags; a local engine or a remote `tracti serve`;
                             the jobs client (jobs_access)
    settings.rs              the app's preferences (desktop.toml)
    state.rs                 app state; requests through tracti_view::worker
    jobs.rs                  the Jobs view's state and its own worker
    theme.rs                 roles (ui.md tokens) from Rune's system theme
    ui/                      one module per view, widgets.rs for components
    tests.rs                 headless tests on a synthetic engine
crates/tracti-view/          what the TUI and desktop share: plan cards,
                             usage shares, compute readings, ranges,
                             formatting, the worker; jobs.rs: the jobs
                             worker, queue grouping, wording, log escaping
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
`--no-pull`, `--no-poll`, `--jobs URL`. `tracti-desktop jobs …` prints an
error and exits 2 before anything else: the desktop is never a jobs
command or a worker agent. Locally the app does what `tracti tui` does: scans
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

## Jobs

The Jobs view is a client of an orchestrator, on every platform, through
`tracti_client::JobsClient` ([jobs.md](jobs.md)). The desktop does not
depend on `tracti-jobs`, never opens `jobs.db` and never starts an agent.
The orchestrator is `--jobs URL`, else `jobs_orchestrator` in
`desktop.toml` (Settings › Jobs), else `[client] orchestrator` in
`jobs.toml` for interactive runs (`Jobs::source` says which; saving the
jobs.toml address unchanged keeps the setting empty). The usage flag
`--remote` is independent. Settings offers no machine choices: peers are
SSH destinations, and nothing the app has records where a machine's
jobs listener is; it never probes for one. Addresses are `https://` with
the jobs port, 7879 by default.

`backend::jobs_access` uses `tracti_client::jobs_config` for the shared
path, settings, exact endpoint exceptions and remote open. It gives the
worker two functions (`tracti_view::jobs::Access`): `open` builds the
client, which can ask Tailscale or DNS about the address, and `saved`
reads the credential file and nothing else. A missing credential returns
`NotFound` at open, mapped to `Problem::NoCredential` so the view can
point to Settings and show the two steps that save one: `tracti jobs
token` on the orchestrator, then `tracti jobs remote add '<url>'` here.
`tracti_view::jobs::register_command` quotes the address for a shell.
`remote add` refuses a terminal as its input, so the view says to pipe
the line in or redirect it from a private file.

Settings › Jobs › Credential is a secure Rune `TextEdit`
(`jobs::CredentialField`: masked, no undo, copy or IME, wiped on clear
and drop) for the registration line `tracti jobs token` prints, a secret.
Save hands the text to `backend::save_credential`, which calls
`jobs_config::save_remote` (validation, a 0600 file in a 0700 directory,
an atomic rename) and nothing else; the field is cleared whatever
happens, and when Settings closes. Library errors are shown escaped. The
app never shows a credential or keeps it in its state: whether one is
saved comes from the offline check (`Request::Credential` on the jobs
worker, sent on entering Settings and after a save) and from each board's
outcome (`jobs::Credential`). The check also drops the open client, so
the next board uses a new credential. Never open the client to show the
saved state: opening Settings must not touch the network. An address that
Tailscale does not verify is therefore reported by the Jobs view, not by
Settings.

Requests go to a second worker thread (`tracti-jobs`,
`tracti_view::jobs::serve`), separate from the usage worker, so a slow or
failing orchestrator never delays a usage view. It builds the client on
its thread when first asked, and again after a refused credential. Slots
are `Board`, `Detail`, `Log`, `Cancel` and `Credential`; replies carry a
generation and stale ones are dropped. A board is two requests: the nodes
and one `list_filtered` (`board_query`: every active job and the 20
latest finished), whose summaries give each row its last attempt and
finish time. From an older orchestrator without summaries (it ignores the
query; the client filters) the board falls back to a `get` for each
active non-queued job and each listed finished one, caching finished
details. Nodes show reserved against capacity when `JobNode` reports
both, else reserved figures summed from the active attempts; a fence
pending is its own condition. `tracti_view::jobs::Facts` words the age of
a node's stored facts (`NodeProbe.observed_at`): `3s ago`, or `clock
skew` when the time is more than 5 seconds ahead of the local clock (up to
that reads `0s ago`, as in the CLI's `inventory_age`). It has the
Inventory column, or a line under the node when the window is too narrow
for one. The probe's diagnostic (escaped) and the Tailscale SSH notice
follow under the node's row. The board reloads every 5 seconds while
Jobs is visible. While another view is open, check the selected job's
detail every 5 seconds until it finishes, even if it is still queued
or the worker withholds the log. Leave the board alone until Jobs is
visible again.

Follow the log every 2 seconds while the job runs, even in the background.
Keep the last 256 KiB. When the detail first reports completion, read from
the saved offset through EOF even if an earlier poll already reached EOF.
On `Unavailable`, keep the offset and retry every 2 seconds while the job
runs. After completion, retry the final read automatically up to three
times at the same interval. If it still fails, keep the error visible
until **Refresh** resumes the read from that offset.

The first read uses `LogChunk.total` to start at the last 256 KiB of a longer log
(`LogRead.start`; the tail then begins on a whole line); without a total
it reads from the start. A reported length below the requested offset
resets the tail and partial UTF-8 sequence, warns about possible missing
output and starts a fresh read at zero. A forbidden log read shows the server's message
as it is (the worker may have withheld a secret value) and, unlike a
forbidden board or detail, does not reopen the client: it says nothing
about the credential. Following stops until the job is opened again. The
view never reads outputs. Job output is untrusted:
`tracti_view::jobs::LogTail` (logs) and `clean` (every other remote
string) escape control characters except newline and tab, every format
character (Unicode category Cf: bidi controls, zero-width characters,
U+FEFF, tag characters, …), and line and paragraph separators before
anything is drawn.

Cancel is the only change, and only after confirmation (`Jobs::confirm`
must name the selected job).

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
usage and accounts. The jobs scenes run over a synthetic `JobsApi`
(`tracti_view::jobs::sample`), never an orchestrator: `jobs`, `jobs-detail`
(a running job and its long log, opened at its tail, ending in a hostile
line), `jobs-rotated` (a shorter retained log), `jobs-cancel` (the confirmation), `jobs-withheld` (a log the
worker withholds), `jobs-empty`, `jobs-error` (an orchestrator that
stopped answering), `jobs-unconfigured`, `jobs-credential`, `jobs-legacy`
(an older orchestrator: no summaries, capacity, node facts or log length)
and `settings-jobs` (the orchestrator from jobs.toml, no credential saved;
take it at `--size 1240x1500` to see the group). Snapshot them with `--db` on a throwaway file and
`TRACTI_CONFIG`, `TRACTI_JOBS_CONFIG` and `TRACTI_JOBS_STATE` pointing
into a temporary directory. The `update` scene shows a synthetic newer release in the sidebar.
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
