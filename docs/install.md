# Installing tracti

## Release downloads

[GitHub Releases](https://github.com/anthonylu23/tracti/releases) lists
available builds. Pick the archive for your operating system and CPU
(`uname -sm`). The CLI includes the TUI. The desktop app has a separate
archive. If there is no matching binary, use the source instructions below.

1. Download the archive and `SHA256SUMS`. Compare the archive's
   `shasum -a 256` output with its entry in `SHA256SUMS`. For Development,
   match the release title to the versioned `SHA256SUMS-v…` and archives.
2. Extract it with `tar -xzf <archive>`. Put `tracti` on your `PATH`, for
   example in `~/.local/bin`, and check `tracti --version`.
3. For desktop, extract into a temporary directory. From there, run
   `./tracti.app/Contents/MacOS/tracti-desktop --install` on macOS or
   `./tracti-desktop --install` on Linux. Open and pin the installed copy.
   The [runtime requirements and macOS signing limitations](#the-desktop-app-optional)
   apply to downloads too. Older packages may lack `--install`.

## Prerequisites for building from source

- **Rust 1.90 or newer**, installed with [rustup](https://rustup.rs).
- **A C compiler.** The bundled SQLite and the TLS library (aws-lc) are
  compiled from C during the build.
  - Debian/Ubuntu: `sudo apt install build-essential`
  - macOS: `xcode-select --install`

Linux and macOS are supported. Windows is not supported yet.

## Install the CLI

```sh
git clone https://github.com/anthonylu23/tracti && cd tracti
cargo install --locked --path crates/tracti
```

This puts `tracti` in `~/.cargo/bin`. Make sure that directory is on your
`PATH` (rustup's installer normally adds it). Then check:

```sh
tracti --version
tracti usage          # scans your local logs and shows the last 7 days
```

The first run scans every log Claude Code, Codex and Antigravity have
written on this machine, so it can take a little longer than later runs,
which read only what is new.

## Next steps (optional)

- `tracti skill install` teaches your agents to answer usage questions with
  `tracti`, and `tracti hooks install` records who launched each session.
  See [agents.md](agents.md).
- To see several machines from one, install `tracti` on each, then add the
  others as peers: `tracti peers` lists the machines on your tailnet and in
  `~/.ssh/config` and checks each one, `tracti peers add HOST` adds one, and
  the desktop app does the same under Settings › Machines. See
  [multi-machine.md](multi-machine.md).
- Map directories that are not git repositories to projects, and set other
  options, in the config file. See [configuration.md](configuration.md).

## The desktop app (optional)

The desktop app lives in `desktop/`, a separate Cargo workspace with its own
toolchain. To install or rebuild from the repository root, use the command
for your platform.

```sh
scripts/bundle-mac.sh --install                      # macOS
(cd desktop && cargo run --locked --release -- --install)  # Linux
```

On macOS, the installer reuses `~/Applications/tracti.app` or
`/Applications/tracti.app` and defaults to the user directory on first
install. If both exist, choose the one you intend to keep and move the
other out of Applications first. A read-only location requires manual
administration. On Linux it installs `~/.local/bin/tracti-desktop` and the
`io.github.anthonylu23.tracti` launcher and icon under `$XDG_DATA_HOME`
(default `~/.local/share`).

- **Toolchain.** `desktop/rust-toolchain.toml` pins Rust 1.99.1; rustup
  installs it automatically the first time you build there. The CLI is not
  affected.
- **Rune.** The app is drawn with [Rune](https://github.com/anomalyco/rune),
  a pre-release Rust UI toolkit pulled as a git dependency at a fixed
  commit. The first build downloads and compiles a lot; later builds are
  incremental.
- **Linux** needs Vulkan or OpenGL drivers plus libxkbcommon and
  libwayland. On Debian/Ubuntu, for example:

  ```sh
  sudo apt install mesa-vulkan-drivers libvulkan1 libxkbcommon-dev libwayland-dev
  ```

- **macOS.** The app is signed ad hoc and not
  notarized: it runs on the Mac that built it, and on another Mac
  Gatekeeper asks before the first launch (right-click › Open).

See [desktop.md](desktop.md) for using it.

## Upgrade

The TUI and desktop app check GitHub on launch, every six hours and after
sleep. From desktop **Settings → Updates**, choose **Update and Restart**
or enable **Auto-update** and restart when ready. Leave **Include CLI
and TUI** on to keep the local CLI at the same release. If the desktop
is current, **Update CLI and TUI** updates only the older CLI. You can
also press `U`, then `Enter` in the TUI to update and restart it directly.

In-app updates use the published Linux x86-64 (glibc) and Apple silicon
packages. Each selected archive is verified against its SHA-256 manifest before
installation. No source checkout or Rust toolchain is needed.

- **Desktop** requires a release build of `tracti-desktop` or `tracti.app`
  outside the Cargo build tree in a directory you can write to, such as
  `~/.local/bin` or `~/Applications`.
- **CLI** supports an existing user-owned executable at `~/.cargo/bin/tracti`
  or `~/.local/bin/tracti`. A configured `CARGO_INSTALL_ROOT` or `CARGO_HOME`
  sets the Cargo location. The desktop follows the first `tracti` on
  `PATH` if supported, or looks for a single supported copy when the app
  has no CLI on its path. It skips links, wrappers and system installs.
  The updater replaces the binary in place. Cargo's installation records
  still reflect the last `cargo install`.

For the first upgrade from a version that replaced the entire Mac app,
quit Tracti and use the **new** package's `--install` command above. An
older running updater still uses its original replacement behavior. A Dock
pin to a build folder or a deleted copy may need to be corrected once.
Subsequent updates exchange the signed `Contents` inside the installed app.
A background update takes effect when you restart or next open Tracti.

Use your package manager for managed installations. For manual upgrades,
quit the app, verify the archive and repeat the release install steps.
[Update channels](desktop.md#updates) apply to in-app downloads.

For a source checkout, update your branch and reinstall the CLI.
The Stable TUI also shows a Cargo command for the specific release tag.

```sh
cd tracti && git pull
cargo install --locked --path crates/tracti
```

Stored usage is migrated and repriced automatically on the next run. If you
use the desktop app, repeat the platform install command above. Installed
hooks and the skill keep working. The skill reads its instructions from
the installed `tracti`, and hooks run the installed binary by path.

### Going back to an earlier version

1. If you use the desktop app, turn off Auto-update in its settings. Install
   the older version, and the older app. If they open the database, you are
   done. 0.1.8 and 0.1.9 use the same schema.
2. Otherwise tracti reports `database schema vX is newer than this build of
   tracti (vY)`. Quit every tracti that is still running, including
   `tracti serve` and the desktop app. If other machines sync from this one,
   stop tracti there too until you have finished.
3. Go to the database's directory, `~/.local/share/tracti` by default. If
   `tracti.db` is a symbolic link, go to the file it points to and leave the
   link alone. If the file has another name, use that name instead of
   `tracti.db` in the next steps.
4. Find the copy `tracti.db.vN.bak` with the highest N that is not above vY.
   If there is none, keep the database and the newer version.
5. Move `tracti.db`, `tracti.db-wal` and `tracti.db-shm` into another
   directory (the last two may not exist). Check that none of the three is
   left, then copy the backup to `tracti.db`.
6. Run `tracti usage`. If it works, start the rest again.

tracti makes that copy just before it upgrades a database from schema vN, and
keeps three. Versions before 0.1.9 upgrade without one.

The next scan reads this machine's usage since the copy from the logs it
still has, and the next sync pulls the other machines' usage again. Peers do
not send this machine's own usage back. Usage whose logs are gone,
allocation changes and local meter or resource samples made since the copy
are not restored, so keep the files you moved.

## Uninstall

Remove hooks and the skill before deleting a downloaded binary. For a
Cargo installation, use `cargo uninstall` as shown below.

```sh
tracti hooks uninstall      # remove tracti's session-start hooks
tracti skill uninstall      # remove the agent skill
cargo uninstall tracti
```

For the desktop app, remove the installed `tracti.app` or
`~/.local/bin/tracti-desktop`. On Linux also remove
`applications/io.github.anthonylu23.tracti.desktop` and
`icons/hicolor/256x256/apps/io.github.anthonylu23.tracti.png` under the
data directory above.

Optionally delete the data and the config:

```sh
rm -r ~/.local/share/tracti ~/.config/tracti
```
