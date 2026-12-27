# The desktop app

`tracti-desktop` has the same eight views as the [terminal UI](tui.md),
plus [Jobs](#jobs). It runs on macOS and Linux.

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
`--no-poll`, as for the CLI, and `--jobs URL`, the [jobs](#jobs)
orchestrator for this run (`--remote` does not choose it). Only one copy runs at a time; a second launch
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

The **Jobs** group chooses the orchestrator and saves its credential.

- **Orchestrator**: the address of the `tracti serve` that runs your
  [job queue](jobs.md#more-than-one-machine), such as
  `https://antpc:7879` (or `https://127.0.0.1:7879` on that machine). The
  field shows the one in use and the line under it says where it comes
  from: saved in the app, or `[client] orchestrator` in
  [jobs.toml](jobs.md#client), which the CLI uses too. **Save** stores an
  address in the app and the Jobs view uses it at once; saving the
  jobs.toml address unchanged, or an empty field, keeps following
  jobs.toml. `--jobs URL` overrides both for one run. Type the address:
  the app does not offer your machines as choices, since it knows their
  SSH destinations, not where their jobs service listens.
- **Credential**: whether a credential is saved on this machine for that
  orchestrator. Opening Settings only checks the saved file and contacts
  nothing. To save one, run `tracti jobs token` on the orchestrator to
  print its registration line, paste the whole line into the masked field
  and press **Save**. The line is a secret. It is stored as `tracti jobs
  remote add` stores it (a private file beside jobs.toml), and the field
  is cleared at once, and whenever Settings closes. The app never shows a
  saved credential and never keeps it in `desktop.toml`. A refused paste
  shows why, and nothing is written.

The Data group shows where the data comes from (database or server), this
machine, and the config file.

## Jobs

**Jobs** (⌘9) shows the [compute job queue](jobs.md) of the orchestrator
selected by the flag, setting or shared configuration. The app never runs jobs or
opens the jobs database, and needs the orchestrator's credential saved on
this machine, as for `tracti jobs --remote`. Without one, the view shows
the two steps that save it:

1. On the orchestrator, print its registration line, which is a secret:

   ```sh
   tracti jobs token
   ```

2. On this machine, paste the line in Settings › Jobs › Credential. Or
   run this with the line piped in or redirected from a private file (it
   does not accept a line typed at a terminal):

   ```sh
   tracti jobs remote add 'https://antpc:7879'
   ```

See [Client](jobs.md#client) for more about registration.

The view has a line with the orchestrator and the running and queued
counts, then:

- **Nodes**: each worker's condition (ready, draining, fence pending
  while a forced loss waits for the worker to confirm its fence, or why it
  is blocked, such as unreachable), its last contact, the age of its
  stored inventory, and the CPUs, memory and GPUs reserved on it, each as
  a meter against what the node offers (`6/16`, `16/64 GiB`), then its job
  count. A node that reports no capacity (an older worker or orchestrator)
  shows the reserved figures alone. An inventory time up to 5 seconds
  ahead of this machine's clock reads `0s ago`; further ahead reads `clock
  skew`. In a narrow window the age moves to a line under the node. Any
  diagnostic and the Tailscale SSH notice appear there too.
- **Queue**: running jobs, then queued jobs in submission order,
  then the 20 most recently finished. The scheduler considers priority
  and rotates between projects, so jobs can start in a different order.
  Each row shows the
  state, number, name, project, priority, node, requested resources, run
  time (or time waiting) and result. A queued job says what it waits for
  (`waits: cpu pool`).
- **Detail** (click a row; beside the queue when the window is wide):
  state, image and resources, project and tags, output collection, the
  log, attempts (node, times, exit code and out-of-memory evidence) and
  events. A long log opens at its end (its last 256 KiB, when the
  orchestrator reports its length; an older one is read from the start),
  then follows a running job every 2 seconds, keeping the last 256 KiB.
  If the log is temporarily unavailable, the app retries every 2 seconds
  while the job runs. Once the job finishes, the app reads the last lines
  and retries an unavailable log up to three times. If the read still
  fails, the error stays visible. Use **Refresh** to try again from the
  last offset.
  If the worker reports a shorter log, the app reloads the retained
  log and warns that output may be missing.
  Control characters and invisible format characters in job
  output (text-direction overrides, zero-width characters, the byte order
  mark) are shown as escapes (`\u{1b}`, `\u{202e}`, `\u{200b}`), never
  interpreted. The same goes for names and errors from the orchestrator.

**Cancel job…** in the detail asks for confirmation before it sends
anything; it is the only thing the view changes. To submit, drain or
resolve jobs, use [`tracti jobs`](jobs.md).

The board refreshes on opening the view, every 5 seconds while it is
shown, and with Refresh: one listing of the active jobs and the latest
finished ones, plus the nodes. Only an older orchestrator, whose listing
lacks summaries, costs a request per running or finished row. When the orchestrator stops answering, the last
board stays, marked stale, under the error. While another view is
shown, the app checks the open job every 5 seconds until it finishes,
even if it is still queued or the worker withholds the log. The board
waits until you return. The same log reads and retry limits apply in
the background.

## Keys

Everything is clickable; keys are shortcuts and are not shown in the
window.

- `1`–`9` (or ⌘1–⌘9) switch views, `r` cycles the range, ⌘R refreshes,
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
