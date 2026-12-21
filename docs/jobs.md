# CPU jobs on Linux

Run commands in Docker under a local worker policy. Start on one
machine with the same Unix user for all steps. The scheduler and worker
are independently opt-in. GPU launches are unavailable. See
[More than one machine](#more-than-one-machine) for the remote candidate.

## Set up

Install Docker with the local socket at `/var/run/docker.sock`, runc, init
and CPU, memory, swap and PID limits. The worker needs access to the
daemon. Treat that access as privileged. Choose trusted images already
installed locally. The worker never pulls images.

Create `~/.config/tracti/jobs.toml`. Choose a unique, permanent
`controller_id` for this queue. Replace the example before enrollment.

```toml
[orchestrator]
enabled = true
controller_id = "my-workstation-queue"
tick_ms = 2000
retention_secs = 604800
max_queued_per_submitter = 32
max_running_per_submitter = 4
bypass_limit = 3
max_launch_refusals = 3

[worker]
enabled = true
pool = { cpus = 2, memory = 2147483648 }
reserve = 1073741824
allowed_images = ["busybox"]

# Optional named host data
# [worker.volumes.data]
# path = "/srv/datasets"
# read_only = true
```

All policy sizes in TOML are bytes. The pool caps jobs in aggregate.
Reserve leaves memory for other work. The numbers shown for the
orchestrator are its defaults. Both `enabled` flags default to false.
Set a positive tick interval and bypass limit. Unknown keys fail.
Restart the scheduler after upgrading Tracti or editing its settings.
The worker reloads its own policy for every request.

```sh
tracti jobs worker
tracti jobs nodes add local
tracti jobs nodes
```

The first command reports policy, identity and runtime checks. Adding a
node enrolls the local worker with this controller. An enrolled worker
cannot be shared between queues. Keeping the same mapping makes repeated
adds harmless. A disabled worker still accepts management requests from
its enrolled controller.

For unattended dispatch, start or restart `tracti serve` with your usual
usage settings. For a loopback-only usage server you can run
`tracti serve --listen 127.0.0.1:7878`. It still runs the usage service.
Enabling the scheduler also publishes job routes on eligible listeners.
Without a token file they deny access. See the [network and credential
requirements](#more-than-one-machine) before creating one.
On SIGTERM or Ctrl-C the server allows up to two seconds for the jobs
companion to stop and, with job routes published, up to two seconds for
connections to drain. Without published routes, usage requests drain
to completion. In both cases, the server finishes ongoing usage work
before the runtime's two-second shutdown wait. A first scan of a large
log history can take longer, even with `--no-scan` on `serve`.

Shutdown stops local agent and SSH processes. Containers can keep
running until the scheduler reconciles them after restart. Check job
state before retrying an interrupted operation.
A missing, unreadable or invalid jobs configuration produces one jobs
diagnostic. Usage stays available. If a foreground run owns the queue,
the server keeps trying
to take over after the owner exits. Local queue commands work
without the service. Jobs stay queued until a scheduler runs. A foreground
`run --local` can drive the queue itself.

## Write a job

Inside a Git repository, create `job.yaml`. This example lists the
snapshot, prints a line and saves the listing.

```yaml
name: inspect-source
project: examples
tags: [demo]
image: busybox
command: [sh, -c, "ls -la /work > /outputs/files && echo done"]
resources:
  cpus: 1
  memory: 128MiB
placement:
  nodes: [local]
priority: normal
network: none
grace_period: 5
```

- Supply a name, image, command argument list, positive integer CPUs and
  memory. Use a shell explicitly for pipelines or redirection. The container
  runs as your uid and gid with capabilities dropped and a PID limit.
- Sizes accept bytes and integer binary units like `256MiB` or `4Gi`.
  Shared memory (`resources.shm`) defaults to a quarter of memory, up to
  2 GiB. `resources.burst: true` allows spare CPU time while retaining the
  CPU reservation. Omit GPU settings.
- Network defaults to `on` (Docker bridge). Set `none` for isolation.
  The stop grace period defaults to 30 seconds and accepts 0 through 300.
- `project` defaults to the job file's directory name. Optional `tags`
  merge with `TRACTI_TAG`. Priority is `high`, `normal` (default), `low`
  or `idle`. Omit placement to allow any enrolled node.
- `outputs` defaults to `/outputs`. For a configured volume, add
  `volumes: [{name: data, target: /data}]`. Write access requires
  `read_only: false` on both sides. Use separate absolute mount targets
  that do not overlap each other, `/work` or `/run/secrets`.
- Treat the YAML, argv and `env` mapping as public metadata. For a secret
  use a name, for example `secrets: [HF_TOKEN]`. Put the value in a flat
  TOML map in `secrets.toml` in the worker state directory, owned by you
  with mode 0600. Only give secrets to trusted code. Docker stores them
  in container configuration. The worker screens literal matches in
  logs and outputs, but transformed values can escape. Replacing the
  store can make old logs and outputs unreadable.

### What goes into /work

Snapshot packaging uses `/usr/bin/git`. If Git is installed elsewhere,
set `TRACTI_GIT` to the trusted executable's absolute path.

By default the submitter packages Git-tracked files from the repository
containing the job file. It includes current modifications, omits deleted
files and skips untracked files. To add specific untracked files use
`source: {mode: worktree, include: [scripts/new.py, params.json]}`.
Use explicit file names relative to the repository root. Outside Git an
include list is required, relative to the job file's directory.

`source: {mode: head}` uses the exact committed blobs and executable bits.
`--head` overrides YAML source settings, including extra paths. It fails
without a reproducible commit. With `source: {mode: none}`, the job runs
from the image alone. Snapshots mount read-only at the working directory
`/work`. Review inputs before submitting. Suspected credential files produce
a warning and are **still included**.

Snapshots accept UTF-8 regular files with ustar-compatible names, at most
64 path components, 16,384 entries and 50 MiB including tar padding.
Links, special files, submodules and `.git` paths are rejected. The
recorded SHA-256 identifies the archive. The dirty flag compares the
packaged files with the pinned commit. Trees without a commit are dirty
and show `unborn` or `no-git` in the commit field.

## Submit and follow

```sh
tracti jobs plan -f job.yaml
tracti jobs submit -f job.yaml --idempotency-key demo-001
tracti jobs list --finished-limit 20 --newest-first
tracti jobs list --state running --state uncertain
tracti jobs show 1
tracti jobs logs 1 --follow
tracti jobs wait 1
tracti jobs fetch 1 --to results
```

Use the job ID returned by submit. `plan` packages locally and shows
the resolved input, hashes, eligible nodes and exclusion reasons. It
makes no reservation or upload. A plan pinned with `--node` contacts
only that worker. When a worker is busy or offline, an unpinned plan
can still show candidates elsewhere. Check the `excluded` entries for
`unreachable`. Before uploading, `submit` checks your
key and queue limit. It checks them again when enqueueing.
Reuse the same key to retry a submission. A different resolved job under
the same key fails. Without a key each invocation generates a fresh one.

`plan`, `submit` and `run` accept `--name`, `--project`, `--priority`,
`--cpus`, `--memory`, `--node`, `--head` and `--idempotency-key`.
Overrides apply before resource defaults. To run in the foreground use

```sh
tracti jobs run -f job.yaml --local
```

This pins placement to the enrolled local node and streams logs. Ctrl-C
requests cancellation. If the queue is temporarily busy, the command
keeps trying to record the request. If the scheduler has no owner,
`run --local` drives the **whole queue** until the job finishes. Otherwise
it follows the existing owner and can take over when that owner stops.
When the followed job finishes, the foreground owner stops scheduling
before reading the last logs. Shutting down the server or foreground
scheduler interrupts its worker calls. Other running containers continue.
The next scheduler reconciles interrupted launches. Queued jobs
wait for another owner. Start `tracti serve` to continue dispatch and
reconcile any jobs that finished in the meantime.

`list` shows state, node, exit code and pending reason in one queue read.
Repeat `--state` for multiple states. `--finished-limit N` keeps the N most
recent completions among matches, including failures and cancellations.
Completion is when the queue first records a terminal outcome. A later
confirmed exit stays on the attempt.
Use zero to see only unfinished jobs. `--newest-first` sorts by submission
time. Without flags the list contains every visible job in ID order.
Each JSON row includes the last attempt if any, its reservation, timestamps
and exit evidence, and pending cancellation, removal and resolution flags.
An older server may omit this summary.

`show ID` adds
attempts, recent events, inputs and collection status. Use `show ID --json`
for the full detail. `logs ID` reads retained logs.
On a terminal, logs preserve printable text, newlines and tabs. They
escape other controls, invalid bytes, line and paragraph separators and all Unicode format characters,
including direction marks and zero-width characters. Human-readable job
fields and errors also escape format characters. Redirection and pipes preserve the
original bytes. Use `logs ID --raw` only if you trust everything that
could have written to the log. It allows terminal control sequences.
Add `--follow` to poll until terminal. Docker rotates logs, so offsets
can shift. `cancel ID` cancels a queued job immediately or requests a
fenced stop. A remote request returns once the queue records the change.
Repeating `cancel` while the job is `cancel_requested` leaves the pending
stop alone. The scheduler retries unconfirmed stops. Use `show ID` for
progress or `wait ID` to poll for the outcome. Neither drives the queue.
Both `wait` and `run` return the container status. Cancellation returns 130, launch
failure without a container exit returns 125 and a resolved loss returns
126. An OOM with exit code zero returns 137. Check the job state to
distinguish a container that returned the same number.

Out-of-memory detection is best effort. Docker can publish the flag
late or miss it. For exit 137 without the flag, the worker checks for
an OOM event for that container, then rechecks the flag if needed. The same code can result from
a forced stop. Without positive evidence, `show` reports `OOM unknown`.
In JSON, `oom_evidence` is `inspect`, `event` or `unknown`. The legacy
`oom` boolean is true for a confirmed OOM. False is inconclusive.

All commands except the protocol endpoint support `--json`. The token,
public key and authorization line print as JSON strings. The CLI
prints the API response. `logs` emits one compact JSON object per chunk
with base64 bytes. Its optional `total` gives the length of one worker
read for a bounded tail request. A session can reuse that read. Rotation
can change the bytes at an offset even if the length stays the same.
Jobs with secrets omit the length. `run --json` streams logs on stderr
and prints the final job detail on stdout. An accepted removal prints JSON `null`,
including when remote cleanup is still pending.

## Compute by project and node

```sh
tracti jobs stats --since 24h
tracti jobs stats --since all --json
```

The default is seven days. The same durations as `tracti usage --since`
work here, including `today`. Each group shows job and attempt counts by
latest outcome, queue wait and reserved core-hours, memory GiB-hours and
GPU-hours. A retry adds an attempt. A job counts once per project and
once on each node it used. A worker that never received a queued job
gets no share of that job's unassigned wait.

Time is split at the range boundary. Two cores reserved for half an hour
in range contribute one core-hour regardless of CPU utilization. A running
attempt with a confirmed start counts through the current time. Finished
compute requires a confirmed start and end. Uncertain and lost attempts
have separate counts and contribute no estimated runtime. Reconciliation
can replace an uncertain result with a confirmed one. If a worker later
confirms both times for a lost attempt, the report includes its runtime.
The job stays lost and keeps its original finish order.

Stats use the same fixed start and end as the queue display. During
cancellation or loss resolution, a worker can confirm those times
before the scheduler can release the reservation.
Each time can be off by the delay of the reply carrying it, or by the
full interval between its lower bound and receipt if the worker clock
steps before the reply or an older worker omits its clock sample.

The queue keeps accounting history across output expiry and `jobs rm`.
The report stays separate from usage, plan meters and sync.
Pre-release draft databases are incompatible and require fresh jobs state.

## Retrieve and clean up

Wait for a stable result before fetching. `fetch ID` defaults to
`job-ID/`. Use `--to DIR` to choose a directory and `--force` to replace
regular files. **Use a destination only you can write to**, including
its subdirectories. Keep the tree in place while downloading. The CLI
creates new directories privately and refuses links. It checks the total
logical size before creating the destination. The default is 10 GiB.
To raise it, use `tracti jobs fetch 1 --to results --max-size 20GiB`.
Allow space for sparse files to expand. The CLI checks
file sizes and available SHA-256 digests before publishing each file.
A truncated manifest fails. A late error can leave earlier verified files
in place. Large files or manifests can exceed the worker's hash budget.

The last attempt's container, logs and shared output tree expire together
after the scheduler observes completion. The default is seven days.
Collection runs while the scheduler is active. Remote `rm ID` records a
request to remove a finished job. If the worker needs to clean up, the
scheduler collects the data and removes the entry after confirmation.
Check `show ID` for pending cleanup or errors. Fix any filesystem problem
and let the scheduler retry. A missing container requires a recorded exit
or a worker fence. The job disappears after removal. Its ID and key stay
reserved.

Without a remote URL the CLI can issue a new stop, fence or cleanup
itself, even with the scheduler stopped. Run the scheduler to retry a
pending stop or complete an earlier remote request. After a failed local
cleanup, retry `rm` to remove the entry.

Unreferenced archives and worker snapshots age out under the retention
setting. Cleanup runs on scheduler ticks and worker inventory checks.
Active jobs keep their snapshots. Published archives, worker trees and
partial uploads all get at least one minute of grace, even with
`retention_secs = 0`. If the worker loses a staged snapshot before
creating the container, the scheduler stages it again. These retries
share `max_launch_refusals` with capacity refusals. There is no aggregate
disk quota. The fence journal persists.

## Manage the node and resolve uncertainty

- `drain NODE` pauses new placements. Existing jobs continue.
  `resume NODE` allows placement again when the node is healthy.
- `nodes` compares reservations with the last reported CPU, memory and
  GPU pools. A question mark means unknown. A pending fence is shown
  separately from other inventory conflicts. JSON includes device names
  when reported and `in_pool` for each GPU. A visible GPU alone does
  not enable GPU jobs. Use `nodes probe` to contact workers. Check each
  result separately. A worker with both remote request slots occupied
  reports `unreachable` for that probe.
- `nodes remove NODE` requires all active reservations to clear. Fetch or
  remove finished jobs first if possible. An SSH route can be retired
  with a pending forced-loss fence. Re-enrolling the same worker restores
  access to retained logs and outputs even under a new node name. The
  same fence is still required. Local routes
  require all fences to clear before removal.
- A missing, unconfirmed or ambiguous launch blocks placement on the node.
  A matching later observation can restore progress. Use `show ID` to find
  the current attempt, written as `JOB.NUMBER`.
- `resolve-lost 7.1` asks the worker to stop and permanently fence that
  exact uncertain attempt. A remote call saves the request for the
  scheduler. The job keeps its reservation until the worker confirms
  the fence. Confirmation marks the job lost without retry. Use `show`
  to check the pending request and `wait` for the result.
- Use `resolve-lost 7.1 --force` only if you accept that **the container
  may still be running** and writing outputs. A fresh SSH check must
  establish one of the following.
  - The orchestrator cannot resolve the name or its TCP connection
    is refused, unreachable or times out on every address. If any address
    would have less than 500 ms to connect, the check stops without evidence.
  - TCP connects and OpenSSH reports a changed host key for that exact
    destination host. A missing
    known-host entry does not qualify. Investigate key changes independently.
  - SSH authenticates and the probe receives no answer by its deadline.

  A timeout proves only that no answer arrived. An unusable local key,
  failed authentication, any worker reply or an unclassified exit cannot
  authorize the override. The confirmation names the evidence. The
  orchestrator checks again before committing and refuses changed evidence.
  Both variants accept `--yes` to skip the prompt. Forced loss still needs
  a fresh check and records the evidence in the job history. It releases
  the reservation without retry. The worker stays blocked until it
  confirms the fence, including after re-enrollment.

Prefix each command above with `tracti jobs`.

## More than one machine

**Keep remote execution disabled pending a decision on listener
authentication and independent review.** These setup instructions
describe the candidate for Linux CPU jobs. The orchestrator owns the
queue. A client packages files locally and talks
to the orchestrator over HTTP. The orchestrator alone connects to workers
over SSH. None of these roles needs a usage sync peer.

**Plain HTTP cannot verify which process holds the port.** The tailnet
encrypts the connection and authenticates the machine. The client has
no proof that `tracti serve` accepted it. While the service is down,
another local account can bind the port, capture the bearer and submitted
data, and reuse the bearer against the real service when it returns.
Loopback has the same risk. The endpoint checks and the examples below
do not prevent this. Keep remote credentials off such a listener.

Use only machines and accounts you trust with your Docker access and
the data you send. **Exactly-once launch and fencing rely on honest
workers.** A lying worker could start a job, claim it refused the launch
and hide the container. Another worker could then run a duplicate. A false
stop or fence acknowledgement could leave a job writing outputs after
the queue has released its capacity.

### Orchestrator

Use the `[orchestrator]` settings above on one machine. Only enable
`[worker]` there if you want to run containers there too. Protect the
state directory and keep it out of your source repositories. Install
the same build of Tracti on all three machines.

Generate the HTTP credential and the separate worker SSH key on the
orchestrator. Run the first command privately. Its output grants access
to job submission, logs, outputs and worker administration when combined
with an admitted network identity.

```sh
tracti jobs token
tracti jobs key
```

Both commands reuse the existing files in private orchestrator state.
The key command prints only the public SSH key. Keep the private key on
the orchestrator. Share the token **only with trusted submitting clients**.
Keep it out of job files, mounted data, snapshots, worker secret stores,
shell arguments and logs. Use `tracti jobs token --rotate` to replace it.
Repeat `jobs remote add` on each trusted client after rotation. The server
refreshes its token about every 100 ms and rejects cached credentials at
one second of age. Work already accepted can finish. Rotate any credential
exposed in a trace.

Once the transport is settled and reviewed, run `tracti serve` on the
orchestrator. Use the default tailnet and loopback addresses. Binding
beyond these networks exposes the routes on that network too. HTTP itself is unencrypted. Connect
directly over the tailnet or loopback, never through a proxy. A wildcard
listen address (`0.0.0.0` or `::`) disables job routes on **all**
listeners unless `[orchestrator] allow_unspecified_listen = true`.
Usage and scheduling continue independently. On each listener publishing
job routes the server allows 256 concurrent connections, up to 32 per
peer address. All loopback addresses share one allowance. Each new request
has ten seconds for headers, including idle time after the last response,
and ten seconds for the body. These limits also apply to new usage
connections there. With job routes disabled the usual usage listener applies.

Job routes require the token even on direct loopback. Otherwise the
calling tailnet device must belong to the same login as the orchestrator.
Shared and tagged devices are refused. Usage `--allow-login` and
`allow_logins` grant no job rights. A job with networking can reach tailnet
services as its worker machine, including this server's usage API and
allocation writes. It cannot access job routes without the jobs token.
A local relay that strips proxy headers leaves the token as the only
evidence of who sent the request. A wrong token skips the identity query
and may get a faster denial than a valid token from an ineligible peer.

### Worker

Set up the worker policy above on the Docker machine. The forced agent
uses `~/.config/tracti/jobs.toml` and `~/.local/share/tracti/worker`
under the account's home directory. It uses `/usr/bin/docker`.
Run this on the worker with the single public line from `jobs key`
in place of the example.

```sh
tracti jobs worker authorize 'ssh-ed25519 AAAA… tracti-jobs'
```

If you keep policy or state elsewhere, supply absolute paths with
`--config` and `--state` on that command. Inspect the one line it
prints. It starts with `restrict,command=` and pins this installation's
absolute path to `jobs agent --forced`. The worker owner adds that line
to the intended account's `~/.ssh/authorized_keys` after review. Tracti
never edits it. Keep this key separate from sync and interactive access.

Before authorizing the key, check the worker account.

- Use an OpenSSH server that enforces the forced command and `restrict`.
  Disable user-supplied environments (`PermitUserEnvironment no`) and
  limit `AcceptEnv` to harmless values. Never accept shell, loader,
  search path or program overrides.
- Check the login shell and its startup files, including any system
  hooks that run before the forced command. They must be trusted, quiet
  and independent of client input.
- Only the owner or a trusted administrator may control the executable,
  its installation path and every parent directory. Apply the same rule
  to shell startup files, policy, state and SSH configuration. Keep them
  outside writable job mounts.

The agent clears its environment, uses `/` as its working directory,
sets umask `077` and closes inherited descriptors above standard error.
These precautions start only after the shell launches the agent.

### Enrollment and submission

First verify the worker's SSH host key independently and pin it in
the orchestrator account's known hosts. Use a real hostname or address.
Worker SSH uses TCP port 22. Jobs ignore SSH configuration aliases,
forwarding and agent identities.
From the orchestrator, enroll and probe the worker.

```sh
tracti jobs nodes add build --ssh user@worker.example.ts.net
tracti jobs nodes probe
```

Check reachability, enrollment, protocol, worker policy and Docker.
NVIDIA runtime registration is diagnostic only. An incompatible
protocol cannot run jobs. On a lost launch reply, the queue holds the
reservation and pauses placements on that node. Wait for inspection
to confirm the original container before considering manual resolution.
A failed launch alone never permits forced loss.

### Client

Transfer the one-line token through a private channel. On the client,
register the exact destination from a private file or pipe. Run this
command again to replace its credential.

```sh
tracti jobs remote add http://queue.example.ts.net:7878 < /private/queue.token
```

This stores a mode 0600 file beside `jobs.toml`, keyed by scheme, host
and port. Equivalent IPv6 spellings use one file. Omit the final dot
from DNS names. Keep the directory private. A crash or a filesystem that refuses
cleanup during a save can leave a private `.tracti-jobs-credential-<random>.tmp` file there.
Later saves leave that file alone. If directory sync fails
after replacement, the command reports that the new credential is in
place. A crash could still undo that change. The old shared `jobs.token` file
is ignored. Never paste a token into an argument.

Set `[client] orchestrator` on **client machines** in their `jobs.toml`.
Leave it unset on the orchestrator itself for local queue administration.
Setting it there sends even `tracti jobs nodes add` through the remote
client.

```toml
[client]
orchestrator = "http://queue.example.ts.net:7878"
```

```sh
tracti jobs plan -f job.yaml --node build
tracti jobs submit -f job.yaml --node build --idempotency-key example-001
tracti jobs list
```

`--remote URL` overrides this setting. Both clients treat a blank
configured URL as unset. Remote commands read only the client table.
Without a remote URL the CLI opens the local queue and validates host
settings. An unregistered URL fails before a request.
The client connects directly to loopback or to an address that local
Tailscale reports for another device of the same owner. It checks the
exact address it will dial. Human output names the orchestrator on
stderr.

`run --local`, `worker` (including `worker authorize`), `agent`, `token`,
`key` and `remote add` always run locally, even with a remote URL
configured. Remote registration and remote queue commands need the
config path and can run without a local worker data directory.

The desktop shares this file, the exact endpoint exceptions and saved
credentials. Its `--jobs URL` flag takes precedence over Settings › Jobs,
then `[client] orchestrator`. If all three are empty, the Jobs view stays
unconfigured.

If you have independently secured another endpoint, you can add
`allow_unverified = ["https://queue.example.org:8443"]` under `[client]`.
The server must accept that exact host name. For this example its local
host name would have to be `queue.example.org` and the endpoint would
need separate TLS support. Plain `tracti serve` does not provide TLS.
Job routes accept a single Host with an IP literal, `localhost`, the
server's host name, its MagicDNS label or the full name reported by
Tailscale. If the full name is unknown when job routes open, the server
retries about every 30 seconds. Requests using that name receive 403
until the server learns it. The server keeps the first full name it
learns until restart. Restart `tracti serve` after renaming the machine
or the tailnet. A different tailnet's full name with the same label
does not match.
The client exception bypasses the same-owner network check for that exact URL and allows
ordinary name resolution. You still have to register its token. The
endpoint receives that credential and all submitted data. Plain HTTP on
an untrusted network exposes both to anyone who can intercept traffic.

Local, loopback and tailnet submissions share one owner, queue limits
and idempotency keys. The submitting machine and connection type are
recorded for attribution.

An interrupted submission retries with the same key. After a persistent
failure use the same explicit key and unchanged inputs to retry by hand.
Chunk transfers retry the current offset in the same invocation. A new
fetch starts over and still verifies sizes and available digests. Reads
of running jobs can change while downloading. Use stable completed
outputs for reproducible results.

The server handles queue requests separately from calls that wait on
workers. Up to two such calls can wait on one destination at a time.
The client uses these limits per HTTP operation, including any automatic
retry.

| Operation | Seconds |
| --- | ---: |
| Queue reads, submit, upload, cancel, drain, resume, remove job or node, ordinary loss resolution | 20 |
| Forced loss evidence check or forced resolution | 40 each |
| Probe nodes | 85 |
| Add a node, plan, read logs or outputs, get a manifest | 145 |

Polling and transfers can take longer. Remote control requests return
after the queue commits. The scheduler completes pending worker actions.
After an interrupted, malformed or mismatched reply the outcome may be
unknown even if the command reported an error. Check `jobs show ID`,
`jobs list` or `jobs nodes` before retrying.

## Locations

`TRACTI_JOBS_CONFIG` overrides the file beside `TRACTI_CONFIG` (normally
`$XDG_CONFIG_HOME/tracti/jobs.toml` or `~/.config/tracti/jobs.toml`).
`TRACTI_JOBS_STATE` overrides the private, owner-only `worker/` beside
`TRACTI_DB` (normally `~/.local/share/tracti/worker`). Keep the state
directory mode 0700 and its parents under your control. The queue and
archive store live in `orchestrator/` inside it. Protect these files
together. Deleting state can lose ownership, fences or job history.
Usage sync never transfers job state. See the [developer guide](dev/jobs.md)
for recovery and protocol details.
