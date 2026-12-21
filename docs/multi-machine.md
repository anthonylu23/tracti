# Several machines

Every machine records its own usage in its own database. To see all of
them from one machine, install `tracti` on each and list the others as
*peers* on the machine you look from. There is no server to run and
nothing runs in the background: peers are pulled over SSH when you look.

For compute jobs, follow [More than one machine](jobs.md#more-than-one-machine).
That setup has a separate API, credentials and restricted worker key.
Enrolling a usage peer grants no job access.

## Adding machines

On the machine you look from:

```sh
tracti peers                    # list what could be added, each one checked over SSH
tracti peers add HOST           # add one (only if the check passes; --force adds anyway)
tracti peers rm HOST            # stop pulling one; what was pulled from it stays
tracti peers probe HOST         # check one address
```

In the desktop app, Settings › Machines does the same ([desktop.md](desktop.md#settings)).

`tracti peers` lists the machines already configured, the nodes on your
tailnet (from the local `tailscale status`; no sign-in is needed beyond
Tailscale's own), and the hosts named in `~/.ssh/config` (code forges such
as GitHub are skipped). A machine found in several places is listed once.
Only nodes owned by your Tailscale login that are online are listed;
`--all` adds shared, tagged and offline nodes. Phones and tablets are never
listed.

Each machine is then tried the way a pull would reach it: `ssh` without a
prompt, running `tracti sync export` there, asked only who it is (a few
seconds at most, all machines at once; `--no-probe` skips this). The
answer is its tracti version and one of:

| State | Meaning | What to do |
|---|---|---|
| ready | It can be pulled | Add it |
| incompatible | Its tracti speaks another sync protocol | Install the same version on both |
| tracti not installed | SSH works, `tracti` is not on its non-interactive `PATH` | Install it, or set `command` |
| needs a key | It refused every key offered | Set up a key (below) |
| unknown host key | This machine has never connected to it | Run `ssh HOST` once and accept the key |
| needs sign-in | Tailscale SSH wants a browser check | Run `ssh HOST` once and sign in |
| no SSH server | It answers, but nothing listens for SSH | Turn on Remote Login (macOS), `sshd`, or Tailscale SSH |
| offline | Asleep, offline, or the name does not resolve | Wake it and check again |

A tailnet node is checked by its MagicDNS name. Because WireGuard already
proves which node that is, its SSH host key is accepted (and remembered in
`~/.ssh/known_hosts`) the first time. Any other address must already be in
`known_hosts`; a host key that *changed* is never accepted.

Removing a peer keeps everything already pulled from it; adding it again
pulls it from the start, and nothing is counted twice. The TUI and the
desktop app pick up added and removed peers on their next pull;
`tracti serve` must be restarted.

Probes record each peer's tracti version. Only the sync protocol has to
match. The [update check](privacy.md#update-checks) compares the
running client with the latest release. Upgrade each peer separately.

## Peers

Peers live in `~/.config/tracti/config.toml`; `tracti peers add` writes
them, or list them yourself:

```toml
[[peers]]
ssh = "you@desktop"

[[peers]]
ssh = "you@laptop.tailnet-name.ts.net"
```

Then `tracti usage --by machine` shows all of them. Before answering,
`tracti` runs `tracti sync export` on each peer over SSH (in parallel) and
stores what is new there; the TUI and the desktop app do the same on their
refresh timer. Only each machine's own rows travel, as token counts (the
puller prices them), and a pull resumes where the last one stopped, so
re-pulling never double counts. `tracti pull` pulls now and reports per
peer; `--no-pull` on any read skips pulling and shows what was pulled
last.

Each database has its own [price catalog](usage.md#price-coverage).
Two machines with different refresh times or local overrides can show
different costs for the same token counts. Use `tracti --remote HOST pricing`
to inspect the server's rates. A remote read never forces a price refresh.

A peer that is asleep or offline keeps the data last pulled from it;
`tracti` says so on stderr and retries it after two minutes (`tracti pull`
retries at once). Any machine can be the one you look from, or several
can: list the peers on each.

Give each machine a different name. The default is the machine's Tailscale
(MagicDNS) name, else its hostname; `[machine] name` in the config sets it
(see [configuration.md](configuration.md)).

On the peer, the export command runs with `~/.cargo/bin`, `~/.local/bin`
and Homebrew added to the `PATH`. If `tracti` is installed elsewhere, set
`command` on that peer:

```toml
[[peers]]
ssh = "you@desktop"
command = "/opt/tracti/bin/tracti sync export"
```

## SSH requirements

SSH must work without a prompt:

```sh
ssh -o BatchMode=yes you@desktop true
```

[Tailscale SSH](https://tailscale.com/kb/1193/tailscale-ssh) works as is,
and so does any key without a passphrase or kept unlocked in your SSH
agent. `tracti` runs the system `ssh` (`$TRACTI_SSH` names another
program), so everything in `~/.ssh/config` applies.

### A key that can only export

If your usual key has a passphrase, you can give `tracti` a key of its own
that can do nothing on the peer but run the export.

On the machine you look from:

```sh
ssh-keygen -t ed25519 -N '' -C tracti-pull -f ~/.ssh/tracti_pull
cat ~/.ssh/tracti_pull.pub
```

On the peer, add one line to `~/.ssh/authorized_keys`, with the public key
you just printed:

```
restrict,command="PATH=$HOME/.cargo/bin:$PATH tracti sync export" ssh-ed25519 AAAA… tracti-pull
```

Back on the machine you look from, add a host to `~/.ssh/config`:

```
Host tracti-laptop
  HostName laptop.tailnet-name.ts.net
  User you
  IdentityFile ~/.ssh/tracti_pull
  IdentitiesOnly yes
```

and use it as the peer:

```toml
[[peers]]
ssh = "tracti-laptop"
```

## `tracti serve`

Optionally, `tracti serve` serves the same API over HTTP, for interfaces
that cannot run `tracti` themselves and for `--remote`:

```sh
tracti serve                                  # tailnet addresses and 127.0.0.1, port 7878
tracti --remote http://desktop:7878 tui       # read from it on another machine
tracti --remote desktop usage                 # a bare host means http://HOST:7878
```

- The usage API is read-only except for allocations (`PUT` and `DELETE
  /v1/allocations`, JSON only), so you can set limits from any client.
- Callers on the tailnet are identified with Tailscale (WhoIs); only nodes
  owned by your Tailscale login may call, unless `--allow-login` or
  `[serve] allow_logins` lists others. Callers on 127.0.0.1 are always
  admitted. Without Tailscale, only local callers are admitted.
- `--listen ADDR` (repeatable) or `[serve] listen` picks the addresses.
- External tools can ask it whether a node is over its allocation with
  `GET /v1/check`; see
  [usage.md](usage.md#checking-limits-from-other-tools).

`tracti serve` is not needed for peers: pulling uses SSH only.

## Installing on another machine

`scripts/deploy.sh HOST` is an optional helper that installs or upgrades
`tracti` on another machine over SSH: it copies the committed tree
(`git archive HEAD`) to `~/.cache/tracti-src` on `HOST` and runs
`cargo install --locked --path crates/tracti` there. `HOST` needs a Rust
toolchain and a C compiler (see [install.md](install.md)). Uncommitted
changes are not deployed.

```sh
scripts/deploy.sh you@laptop.tailnet-name.ts.net
```
