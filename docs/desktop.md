# The desktop app

`tracti-desktop` has the same eight views as the [terminal UI](tui.md).
It runs on macOS and Linux.

**Machines** (⌘5) shows sync status, usage and accounts. **Compute Usage**
(⌘8) shows live resource cards and the last hour of CPU and GPU activity.
The cards refresh every 10 seconds while visible. The time range selector
applies to usage reports and is hidden on Compute Usage.

[install.md](install.md#the-desktop-app-optional) covers building it.

## Updates

The app [checks GitHub](privacy.md#update-checks) on launch, every six
hours and after waking. **Settings → Updates → Check for Updates** runs
the same check on demand. **Refresh** still syncs usage only.

- **Update channel** defaults to **Stable**. Choose **Development** for
  preview builds from `main` when enabled by the publisher. Going
  back to Stable takes effect at the next stable release. To return sooner,
  see [going back to an earlier version](install.md#going-back-to-an-earlier-version).
  Check the linked commit before switching channels. The same choice applies to an included CLI. Switching
  cancels any pending download and turns off auto-update. Re-enable it separately for the new channel.
  If the update is already installed, restart before switching.
- Choose **Update and Restart** in the sidebar or Settings to download,
  verify and install the update, then reopen the app with the same arguments.
  After an update, the next launch restores the view, range, Explore
  filters and grouping, Sessions mode, Efficiency grouping and window
  placement where supported. Unsaved edits are excluded.
  Release notes are available separately in Settings.
- **Include CLI and TUI** pairs the app with the local `tracti` binary shown
  in Settings. If only that binary is behind, **Update CLI and TUI** brings
  it up to date without restarting the desktop. Running terminal sessions
  pick up the change the next time they start.
- **Auto-update** is off by default. When enabled, it installs updates in
  the background. Choose **Restart Now** when convenient or quit and
  reopen normally. Turning it off cancels a pending automatic install.
  Changing the CLI selection cancels the current download and checks again.

New setups include a detected CLI by default. If you had already enabled
desktop auto-update in 0.1.3, turn on **Include CLI and TUI** to extend
that permission. Other machines are always updated separately.
See [supported installations](install.md#upgrade).

## Running it

```sh
open ~/Applications/tracti.app              # macOS, default location
~/.local/bin/tracti-desktop                 # Linux
~/.local/bin/tracti-desktop --remote desktop
```

Locally the app does what `tracti tui` does: it reads this machine's
database, scans the logs before each refresh, and pulls peers, polls
plan meters and [refreshes prices](usage.md#price-coverage) in the
background. With `--remote HOST` it reads another
machine's [`tracti serve`](multi-machine.md#tracti-serve) instead (a bare
host means `http://HOST:7878`).

Other flags: `--db PATH`, `--config PATH`, `--no-scan`, `--no-pull` and
`--no-poll`, as for the CLI. Only one copy runs at a time; a second launch
brings the first forward. A local Cargo build has a separate application
identity and preferences. Closing the window quits the app.

## Refresh

Every view is preloaded, so switching views, or going back to a range
already seen, is instant. Data changes only when it syncs: on the timer,
on live events (a peer pulled, meters polled), or with the **Refresh**
button (⌘R), which also pulls every peer and polls plan meters at once and
reads `Syncing…` until that pass is done.

## Settings

⌘, (or Settings at the foot of the sidebar) opens the Settings view.
Changes apply at once and are saved to `desktop.toml` beside
`config.toml` (`~/.config/tracti/desktop.toml`):

- **Appearance**: System, Light or Dark.
- **Open on**: the range a new window shows.
- **Launch at login** (macOS, from an installed tracti.app).
- **Refresh automatically**: off, 30 s, 1 min (the default) or 5 min.
- **[Auto-update](#updates)** installs desktop releases and defaults to off.

The **Machines** group lists the machines this one pulls from, each with
its last pull and a Remove button (what was pulled from it stays). **Find
machines** looks on your tailnet and in `~/.ssh/config` and tries each
machine over SSH, which takes a few seconds; each one says whether it can be
pulled and, if not, what to do (see
[multi-machine.md](multi-machine.md#adding-machines)). **Add** puts it in
`config.toml` and pulls it at once; **Edit** copies its address to the
field below to change the user (`you@host`). The field takes any SSH
destination: **Check** tries it, **Add** adds it. Shared, tagged and
offline tailnet nodes are listed only when that switch is on. With
`--remote` the group says which machine manages them instead. When there
are no peers yet, the Machines view offers **Find machines** too.

The Data group shows where the data comes from (database or server), this
machine, and the config file.

## Keys

Everything is clickable; keys are shortcuts and are not shown in the
window.

- `1`–`8` (or ⌘1–⌘8) switch views, `r` cycles the range, ⌘R refreshes,
  ⌘, opens Settings, ⌘W closes the window.
- Sessions: `v` switches between tree and list, arrows move, `a` sets an
  allocation on the selected node (or use the button below the tree), `⏎`
  explores it. The limit editor stays visible while the tree scrolls.
  Changing windows loads that window's saved limit. If a refresh changes the
  saved amount or the target disappears, discard the draft and reopen the
  editor. Remove asks you to confirm the target, amount and window.
- Explore: `t` cycles the time breakdown, `⌫` goes up a filter, Esc closes
  the filter list.

For how the app is built, headless snapshots and updating Rune, see
[dev/desktop.md](dev/desktop.md).
