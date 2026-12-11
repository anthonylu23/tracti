# Installing tracti

`tracti` is built from source. There are no binary releases yet.

## Prerequisites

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

```sh
tracti hooks uninstall      # remove tracti's session-start hooks
tracti skill uninstall      # remove the agent skill
cargo uninstall tracti
```

Optionally delete the data and the config:

```sh
rm -r ~/.local/share/tracti ~/.config/tracti
```
