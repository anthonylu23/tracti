# Installing tracti

## Release downloads

[GitHub Releases](https://github.com/anthonylu23/tracti/releases) lists
available builds. Pick the archive for your operating system and CPU
(`uname -sm`). The CLI includes the TUI. The desktop app has a separate
archive. If there is no matching binary, use the source instructions below.

1. Download the archive and `SHA256SUMS`. Compare the archive's
   `shasum -a 256` output with its entry in `SHA256SUMS`.
2. Extract it with `tar -xzf <archive>`. Put `tracti` on your `PATH`, for
   example in `~/.local/bin`, and check `tracti --version`.
3. For desktop, put `tracti.app` in Applications on macOS or run
   `tracti-desktop` on Linux. The app's [runtime requirements and macOS
   signing limitations](#the-desktop-app-optional) apply to downloads too.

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
toolchain:

```sh
cd desktop && cargo run --release
```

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

- **macOS.** `scripts/bundle-mac.sh --install` builds `tracti.app` and
  copies it to `~/Applications`. The app is signed ad hoc and not
  notarized: it runs on the Mac that built it, and on another Mac
  Gatekeeper asks before the first launch (right-click › Open).

See [desktop.md](desktop.md) for using it.

## Upgrade

The TUI and desktop app check GitHub on launch, every six hours and after
sleep. Press `U` in the TUI or select **Update available** in the desktop
sidebar for the release link. You can also check now in desktop Settings.

**Settings → Updates → Auto-update** is optional. It replaces the local
desktop app when a newer stable release is available. Use the standard
`tracti-desktop` executable on Linux x86-64 (glibc) or `tracti.app` on
Apple silicon. Install it outside the Cargo build tree in a directory
you can write to, such as `~/.local/bin` or `~/Applications`. The updater
verifies the package against the release's `SHA256SUMS` before replacing
the app. Relaunch when ready. If an update fails, Settings shows the
error and you can retry with **Check for Updates**.

For manual upgrades, quit the app, verify the new archive and replace
the old binary or bundle at the same path. Restart to use the new version.
The CLI (including the TUI) always uses manual upgrades.

For a source checkout, update your branch and reinstall the CLI.
The TUI also shows a Cargo command for the specific release tag.

```sh
cd tracti && git pull
cargo install --locked --path crates/tracti
```

Stored usage is migrated and repriced automatically on the next run. If you
use the desktop app, rebuild it too (`cd desktop && cargo run --release`, or
`scripts/bundle-mac.sh --install`). Installed hooks and the skill keep
working: the skill reads its instructions from the installed `tracti`, and
hooks run the installed binary by path.

## Uninstall

Remove hooks and the skill before deleting a downloaded binary. For a
Cargo installation, use `cargo uninstall` as shown below.

```sh
tracti hooks uninstall      # remove tracti's session-start hooks
tracti skill uninstall      # remove the agent skill
cargo uninstall tracti
```

Optionally delete the data and the config:

```sh
rm -r ~/.local/share/tracti ~/.config/tracti
```
