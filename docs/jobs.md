# CPU jobs on Linux

Tracti can run commands for you in Docker containers on Linux. Each
machine that runs containers decides what jobs may do there through its
own local worker policy.

Two parts are involved, and you turn each one on separately. The
*scheduler* keeps the queue and decides where and when each job runs; the
machine that holds the queue is the *orchestrator*. The *worker* starts
and stops containers on its own machine, within its policy. A worker that
has joined a queue appears in it as a *node*. Start on one machine and
run every step as the same Unix user. GPU launches are not available.

The jobs listener uses pinned TLS. It was reviewed independently and
has run once between two real machines, with the worker reached through
Tailscale SSH. See [More than one machine](#more-than-one-machine) for
what that run did not cover.

## Set up

Install Docker with its local socket at `/var/run/docker.sock`. Docker
must provide runc, init, and CPU, memory, swap and PID limits. The worker
needs access to the Docker daemon, and you should treat that access as
privileged. Use only trusted images that are already installed locally:
the worker never pulls images.

Create `~/.config/tracti/jobs.toml`. The `controller_id` identifies this
queue. Choose a value that is unique and that you will never change, and
replace the example value before you enroll a worker (see below).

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

All policy sizes in this file are in bytes. `pool` is the most CPU and
memory that all jobs on the worker may use together. `reserve` is memory
the worker leaves free for other work on the machine. `tick_ms` is how
often, in milliseconds, the scheduler makes a pass over the queue; each
pass is a *tick*. The `[orchestrator]` values shown are the defaults.
Both `enabled` flags default to false. `tick_ms` and `bypass_limit` must
be positive. Unknown keys are an error. Restart the scheduler after you
upgrade Tracti or change its settings. The worker rereads its own policy
for every request.

```sh
tracti jobs worker
tracti jobs nodes add local
tracti jobs nodes
```

`tracti jobs worker` checks the worker's policy, identity and Docker
runtime and reports the results. `tracti jobs nodes add local` enrolls
the local worker with this controller. *Enrollment* registers a worker
with one queue under a node name, and an enrolled worker cannot be shared
with another queue. Adding the same node again with the same mapping
changes nothing, so repeating the command is harmless. `tracti jobs
nodes` lists the enrolled nodes. A worker whose `enabled` flag is false
still accepts management requests from the controller it is enrolled
with.

For unattended dispatch, start or restart `tracti serve` with your usual
usage settings. For example, `tracti serve --listen 127.0.0.1:7878` keeps
the usage service on loopback. The usage port never serves job requests.
The configuration above runs the scheduler without opening a jobs port.
The local CLI opens the queue directly. To use the desktop app or a
remote client, see [More than one machine](#more-than-one-machine).

When the server receives SIGTERM or Ctrl-C, it gives the jobs companion
(the part of the server that opens the queue and runs the scheduler) up
to two seconds to stop. The jobs listeners have up to two seconds to
drain. Usage requests drain to completion. The server finishes usage
work before the runtime's own two-second shutdown wait. The first scan of
a large log history can make this take longer, and that scan runs even
when you start `serve` with `--no-scan`.

Shutdown stops local agent and SSH processes, but containers can keep
running. The scheduler reconciles them after it restarts, matching its
records against what the worker reports. Check the job's state before
you retry an interrupted operation.

Without `jobs.toml`, the server prints nothing about jobs.
If the file is unreadable or invalid, the server prints one jobs
diagnostic and usage stays available. If the queue database is busy
during startup, the server reports this once and retries in the
background. The jobs port opens only after the scheduler is running or
ready to take over. If a foreground run (`run --local`, below) owns
the queue, the server keeps trying to
take over and does so after that run exits.

If the scheduler exits or two ticks in a row fail, the jobs listener
refuses new submissions with `Unavailable`. You can still inspect,
cancel and fetch existing jobs. Retrying an accepted submission with
the same key and inputs still returns its job. The server checks for
takeover every half second. New submissions resume when a scheduler
takes over or the next tick succeeds.

Local queue commands work
without the server. Jobs stay queued until a scheduler runs, and a
foreground `run --local` can drive the queue itself.

## Write a job

Inside a Git repository, create `job.yaml`. This example lists the files
in its snapshot, prints a line and saves the listing as an output. The
*snapshot* is the copy of your files that Tracti packages when you submit
a job; it is mounted read-only at `/work` in the container (see [What
goes into /work](#what-goes-into-work)).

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

- Every job needs a name, an image, a command given as a list of
  arguments, a positive whole number of CPUs and an amount of memory.
  The command does not go through a shell, so call a shell explicitly,
  as the example does, if you need pipelines or redirection. The
  container runs as your uid and gid, with capabilities dropped and a
  limit on the number of processes.
- Sizes accept bytes or whole numbers with binary units, such as `256MiB`
  or `4Gi`. Shared memory (`resources.shm`) defaults to a quarter of the
  job's memory, up to 2 GiB. `resources.burst: true` lets the job use
  spare CPU time while still reserving its CPUs. Leave out GPU settings.
- Networking defaults to `on`, which uses the Docker bridge network. Set
  `network: none` to isolate the job. `grace_period` is how many seconds
  a stopping job has to exit. It defaults to 30 and accepts 0 through 300.
- `project` defaults to the name of the directory that contains the job
  file. Any `tags` you set are merged with those in `TRACTI_TAG`.
  `priority` is `high`, `normal` (the default), `low` or `idle`. Without
  `placement`, the job can run on any enrolled node.
- The output directory, `outputs`, defaults to `/outputs`. To mount a
  volume configured in the worker policy, add
  `volumes: [{name: data, target: /data}]`. A volume is writable only if
  both the policy and the job set `read_only: false`. Mount targets must
  be separate absolute paths that do not overlap each other, `/work` or
  `/run/secrets`.
- Everything in the YAML, including the command arguments and the `env`
  mapping, is public metadata. To pass a secret, list only its name, for
  example `secrets: [HF_TOKEN]`. Put the value in `secrets.toml` in the
  worker state directory, as a flat TOML map of names to values. The file
  must be owned by you and have mode 0600. Give secrets only to code you
  trust, because Docker stores their values in the container's
  configuration. The worker screens logs and outputs for literal copies
  of a secret, but a value the job has transformed can get through.
  Replacing the secret store can make older logs and outputs unreadable.

### What goes into /work

Tracti packages the snapshot with `/usr/bin/git`. If Git is installed
elsewhere, set `TRACTI_GIT` to the absolute path of a Git executable you
trust.

By default, the command that submits the job packages the Git-tracked
files of the repository that contains the job file. It includes your
uncommitted changes to those files, leaves out tracked files you have
deleted and skips untracked files. To add particular untracked files,
list them: `source: {mode: worktree, include: [scripts/new.py, params.json]}`.
Give explicit file names relative to the repository root. Outside a Git
repository an include list is required, and its paths are relative to the
job file's directory.

`source: {mode: head}` packages exactly the committed file contents and
executable bits instead. The `--head` flag overrides the source settings
in the YAML, including any extra paths, and fails if there is no
reproducible commit. With `source: {mode: none}`, the job runs from the
image alone. A snapshot is mounted read-only at `/work`, which is also
the working directory. Review your inputs before you submit. Files that
look like credentials produce a warning and are **still included**.

A snapshot may contain only UTF-8 regular files with ustar-compatible
names. It is limited to 64 path components per name, 16,384 entries and
50 MiB including tar padding. Links, special files, submodules and paths
inside `.git` are rejected. The recorded SHA-256 identifies the archive.
The dirty flag records whether the packaged files differ from the commit
they were packaged from. A tree without a commit is always dirty, and its
commit field shows `unborn` (a repository with no commits yet) or
`no-git` (no repository).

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

Use the job ID that `submit` returns. `plan` packages your files locally
and shows the resolved input, its hashes, the nodes that could run the
job and the reason each other node is excluded. It makes no reservation
and uploads nothing. A plan pinned to a node with `--node` contacts only
that worker. When a worker is busy or offline, a plan without `--node`
can still show candidates elsewhere, so check the `excluded` entries for
`unreachable`.

The idempotency key identifies one submission. Before uploading
anything, `submit` checks your key and your queue limit, and it checks
both again when it adds the job to the queue. To retry a submission,
reuse the same key. Submitting a different resolved job under a key that
is already used fails. Without a key, each invocation generates a fresh
one.

`plan`, `submit` and `run` accept `--name`, `--project`, `--priority`,
`--cpus`, `--memory`, `--node`, `--head` and `--idempotency-key`. These
overrides apply before resource defaults are filled in. To run a job in
the foreground, use

```sh
tracti jobs run -f job.yaml --local
```

This pins placement to the enrolled local node and streams the logs to
your terminal. Ctrl-C requests cancellation. If the queue is briefly
busy, the command keeps trying until the request is recorded. If no
scheduler owns the queue, `run --local` becomes its owner and drives the
**whole queue**, not only your job, until your job finishes. Otherwise it
follows the existing owner and can take over when that owner stops. When
your job finishes, the foreground owner stops scheduling before it reads
the last of the logs.

Shutting down the server or a foreground scheduler interrupts its calls
to workers, but other running containers continue. The next scheduler
reconciles any launches that were interrupted. Queued jobs wait for
another owner. Start `tracti serve` to continue dispatch and to reconcile
any jobs that finished in the meantime.

`list` shows each job's state, node, exit code and pending reason, all
from one read of the queue. A new job shows `awaiting tick` until the
scheduler evaluates it. While the next inspection is in progress, `list`
and `show` keep the last recorded reason. Repeat `--state` to include
several states.

A job is `uncertain` when the queue cannot confirm what happened to it on
the worker, for example because the reply to its launch was lost or its
container is missing. The queue keeps the job's full reservation. If the
worker verifies the matching container but cannot confirm its state,
other jobs can use the remaining capacity. Otherwise, uncertainty blocks
new placements on that node. See [Manage the node and resolve
uncertainty](#manage-the-node-and-resolve-uncertainty).

`--finished-limit N` keeps only the N most recent completions among the
matching jobs, counting failures and cancellations as completions. A job
completes when the queue first records a terminal (final) outcome for
it. An exit that the worker confirms later is kept on the attempt and
does not change that time. Use `--finished-limit 0` to see only
unfinished jobs. `--newest-first` sorts by submission time. Without
flags, the list contains every visible job in ID order.

Each time the scheduler sends a job to a worker is an *attempt*. Attempts
are numbered from 1 and written `JOB.NUMBER`, so `7.1` is the first
attempt of job 7. A job gets a new attempt when, for example, a worker
refuses the previous one for lack of capacity. Each JSON row from `list`
includes the job's last attempt, if there is one, with its reservation,
timestamps and exit evidence. It also includes flags for a pending
cancellation, removal or resolution. An older server may leave this
summary out.

`show ID` adds the job's attempts, recent events, inputs and collection
status. Use `show ID --json` for the full detail. `logs ID` reads the
logs the worker has retained.

On a terminal, `logs` preserves printable text, newlines and tabs. It
escapes other control characters, invalid bytes, line and paragraph
separators and all Unicode format characters, including direction marks
and zero-width characters. Human-readable job fields and errors also
escape format characters. When you redirect or pipe the output, `logs`
writes the original bytes. Use `logs ID --raw` only if you trust
everything that could have written to the log, because it lets terminal
control sequences through. Add `--follow` to keep polling until the job
reaches a terminal state. Docker rotates logs, so offsets can shift.
If the worker reports a log shorter than the last offset, `logs --follow`
and `run --local` warn on stderr and replay the retained log from the
start. You may see repeated lines or miss output. A rotation can go
undetected if the log has grown back or the worker omits its length.

`cancel ID` cancels a queued job immediately. It also releases an
unsent reservation immediately if the queue still has proof that delivery
has not begun. Once delivery begins, cancellation requests a fenced stop.
A *fence* is a lasting record on the worker that an attempt must never
start, so a late launch request cannot start it after the stop. If Docker
finishes creating a container after the worker has fenced the missing
attempt, the worker removes it on discovery without starting it. A remote
`cancel` returns once the queue has recorded the change. While the job is
`cancel_requested`, running `cancel` again leaves the pending stop alone.

The scheduler retries a failed stop, fence, cleanup or snapshot transfer
independently of other work on the same worker. If the worker cannot read
a container's state, it still tries to stop a verified writer. When a
stopped container disappears, a confirmed exit already saved by the worker
lets the queue finish the job. An unconfirmed timestamp alone leaves the
reservation in place.

If worker storage fills up, the worker still tries to stop a verified
running job. Free space on the worker so it can save the result and
confirm the request.

A missing Docker listing alone cannot confirm removal. Once the worker
verifies that the container is gone and cannot start again, it confirms
the stop or fence and the queue releases the reservation. The worker
checks Docker's event history for a delayed start and keeps any start,
exit and OOM evidence it can verify. Missing history does not hold capacity.

Use `show ID` to follow progress or `wait ID` to poll for the outcome.
Neither drives the queue. If the queue cannot tell whether a cancelled
or lost attempt ran, `show ID` says `Execution unknown`. In
`show ID --json`, the attempt's `execution` field is `unknown`.

Both `wait` and `run` return the container's exit status. Cancellation
returns 130, a launch failure without a container exit returns 125, and
a resolved loss returns 126. If the system kills a child process for
lack of memory and Docker confirms it, Tracti marks the job Failed and
`wait` returns 137 even if the shell exits 0. A container can exit with
one of these numbers itself, so check the job's state to tell the cases
apart.

If a poll returns `Unavailable`, `wait` and `logs --follow` retry up to
six times. The delay starts at 250 ms and doubles up to 2 seconds.
A successful poll resets the retry count. Log reads resume at the last
confirmed offset. Each HTTP operation still has its own timeout.

If all retries fail, the command exits 75 and reports on stderr that
monitoring ended. The job may still be running. Check `jobs show ID` or
resume with `jobs wait ID`. A container can also exit 75. In scripts,
use `wait --json` and check for the final job detail on stdout. Only
a completed wait prints it.

Once the job finishes, `run --local` uses the same six retries if the
last log read returns `Unavailable`. It resumes at the last confirmed
offset. Ctrl-C stops this final read or its retry delay. If you interrupt
it before the end or the retries run out, the command warns on stderr and
keeps the job's exit status and JSON detail.

To read the retained log from the start, use `tracti jobs logs ID` on
the same machine without `--remote`. Unlike `run --local`, `logs` follows
`[client] orchestrator`. If you set it, make a copy of `jobs.toml` without
that setting. Keep the local worker and orchestrator settings. Use the
copy just for this command, substituting its path and the job ID.

```sh
TRACTI_JOBS_CONFIG=/path/to/local.toml tracti jobs logs ID
```

Out-of-memory (OOM) detection is best effort, because Docker can set its
OOM flag late or not at all. For exit 137 without the flag, the worker
looks for an OOM event for that container, then checks the flag again if
needed. A forced stop can also produce exit 137. Without positive
evidence, `show` reports `OOM unknown`. In JSON, `oom_evidence` is
`inspect`, `event` or `unknown`. The older `oom` boolean is true for a
confirmed OOM. A false value is inconclusive. A later positive OOM finding
for the same exit updates its cause without changing the recorded times
or charges.

Every command except the protocol endpoint (`jobs agent`) supports
`--json`, and the CLI prints the API response. The registration line,
public key and authorization line print as JSON strings. `logs` emits one
compact JSON object per chunk, with the bytes in base64. Its optional
`total` gives the byte length of the log at one worker read. It can
appear on ordinary chunks too, and a session can reuse the same read
for several chunks. Rotation can change the bytes at an offset even if
the length stays the same. Jobs with secrets omit the length and older
workers may omit it too. `run --json` streams logs on stderr and prints
the final job detail on stdout. An accepted removal prints JSON `null`,
including when cleanup on a remote worker is still pending.

## Compute by project and node

```sh
tracti jobs stats --since 24h
tracti jobs stats --since all --json
```

The default range is seven days. The same durations as `tracti usage
--since` work here, including `today`. Each group shows job and attempt
counts by latest outcome, queue wait, and reserved core-hours, memory
GiB-hours and GPU-hours. A retry adds an attempt. A job counts once per
project and once on each node it used. A worker that never received a
queued job gets no share of the time that job waited before it was
assigned.

Time is split at the edges of the range. The figures measure
reservations, not utilization: two cores reserved for half an hour within
the range contribute one core-hour however busy the CPUs were. A running
attempt with a confirmed start counts up to the current time. A finished
attempt counts only if both its start and its end are confirmed.
Uncertain and lost attempts are counted separately and contribute no
estimated runtime. Reconciliation can later replace an uncertain result
with a confirmed one. If a worker later confirms both times for a lost
attempt, the report includes its runtime, but the job stays lost and
keeps its original place in the finish order.

Stats use the same fixed start and end times that the queue displays.
During cancellation or loss resolution, a worker can confirm those times
before the scheduler is able to release the reservation. Each time can be
off by the delay of the reply that carried it. It can be off by the whole
interval between its lower bound and the reply's arrival if the worker's
clock jumps before the reply, or if an older worker leaves out its clock
sample.

The queue keeps accounting history after outputs expire and after
`jobs rm`. The report is separate from usage, plan meters and sync.
Pre-release draft databases are incompatible and require fresh jobs
state.

## Retrieve and clean up

Wait for a stable result before you fetch. `fetch ID` writes to
`job-ID/` by default. Use `--to DIR` to choose the directory and `--force`
to replace existing regular files. **Use a destination only you can write
to**, including its subdirectories, and keep the tree in place while the
download runs. The CLI creates new directories privately and refuses
links. Before it creates the destination, it checks the total logical
size of the outputs against a limit, 10 GiB by default. To raise it, use
`tracti jobs fetch 1 --to results --max-size 20GiB`. Allow space for
sparse files to expand. Before publishing each file, the CLI checks its
size and its SHA-256 digest, where one is available. A truncated manifest
(the worker's list of output files) makes the fetch fail. An error late
in a fetch can leave earlier verified files in place. Large files or
manifests can exceed the worker's hashing budget.

If a literal secret overlaps any part of a requested log or output
chunk, the worker withholds that chunk. Other chunks of the same file
remain readable. A literal secret in a path blocks the manifest. The
error names the kind of data withheld without identifying the secret.
`fetch` stops at the first refusal. `run --local` warns once about
withheld logs and still returns the job's exit status.

Screening guards against accidental disclosure in logs and outputs.
It cannot protect secrets from someone who holds the bearer. That
person can use small requests to learn where a match sits. The manifest
still lists the size and, when available, the SHA-256 hash of a file
that contains a secret.

The worker reports retained containers together with live jobs. When
the inventory needs more than one message, the scheduler checks all
pages of the same snapshot before using it. A missing page leaves the
inventory unconfirmed until a new inspection succeeds.

The last attempt's container, its logs and the shared output tree expire
together, by default seven days after the scheduler observes that the job
has completed. Collection, which removes them from the worker, runs while
the scheduler is active. On a remote client, `rm ID` records a request to
remove a finished job. If the worker needs to clean up, the scheduler
collects the data and removes the job's entry once the worker confirms.
Check `show ID` for pending cleanup or errors. If there is a filesystem
problem, fix it and let the scheduler retry. If the container is missing,
cleanup needs a recorded exit or a fence on the worker. After removal the
job disappears, but its ID and idempotency key stay reserved.

Without a remote URL, the CLI can issue a new stop, fence or cleanup
itself, even while the scheduler is stopped. You need a running scheduler
to retry a pending stop or to complete a request made earlier from a
remote client. After a failed local cleanup, run `rm` again to remove the
entry.

Snapshot archives that no job references, and the snapshot trees unpacked
on workers, age out under the retention setting. Cleanup runs on
scheduler ticks and when the worker checks its inventory. Active jobs keep
their snapshots. Published archives, worker trees and partial uploads all
get at least one minute of grace, even with `retention_secs = 0`. If the
transfer fails on one worker, the scheduler can still use another that
has the snapshot. A failed transfer does not hold up unrelated jobs. If a
worker loses a staged snapshot (one already copied to it) before it
creates the container, the scheduler stages it again. The worker's refusal
counts against `max_launch_refusals`, together with capacity refusals.
Later jobs in the same batch that need that snapshot on that worker
wait for staging without using a refusal. There is
no overall disk quota. The worker's journal of fences is kept
permanently.

The worker can also refuse a launch as `pressured` if concurrent changes
keep it from getting a stable view of available capacity. It first fences
the attempt so it cannot start later. This uses the same refusal limit.

## Manage the node and resolve uncertainty

Prefix each command in this section with `tracti jobs`.

- `drain NODE` stops new jobs from being placed on a node. Jobs already
  there continue. `resume NODE` allows placement again once the node is
  healthy.
- `nodes` compares reservations with the CPU, memory and GPU pools each
  worker last reported. A question mark means a value is unknown. A
  pending fence is shown separately from other inventory conflicts. In
  JSON, the output includes device names when the worker reports them and
  `in_pool` for each GPU. A visible GPU alone does not enable GPU jobs.
  The table shows the age of the last successful inventory the scheduler
  received. A time up to 5 seconds ahead of this machine's clock shows as
  `0s ago`; further ahead shows as `clock skew`. In JSON,
  `probe.observed_at` gives its receipt time. Even a blocked worker can
  have an old inventory. Adding a node wakes the scheduler to check it,
  even with an empty queue. If you enroll locally with no scheduler
  running, the CLI saves the enrollment. The first inventory waits for
  `tracti serve` with scheduling enabled or a foreground `run --local`.
  Until it succeeds, you may see a last contact from enrollment,
  `unknown` for the checks and `?` for the pool. An individual
  check stays unknown if the worker omitted it.
- `nodes probe` takes no node name. It checks every enrolled node live.
  Read each result separately. A worker whose two remote
  request slots are both in use reports `unreachable` for that probe.
- `nodes remove NODE` requires all active reservations on the node to
  clear, so fetch or remove finished jobs first if you can. A node reached
  over SSH can be removed while a forced-loss fence is still pending. A
  *forced loss* is an attempt you have declared lost without the worker's
  confirmation, described below. If you enroll the same worker again,
  even under a new node name, you regain access to its retained logs and
  outputs, and the same fence is still required. A local node can be
  removed only after all its fences have cleared.
- A missing or ambiguous launch blocks new placements on its node.
  If the worker identifies the container but cannot confirm its state,
  an active attempt keeps its full reservation and other jobs can use
  the remaining capacity. Without a matching active reservation, the
  container blocks placement. The cached `nodes` summary can still show
  an inventory conflict for an uncertain attempt. Use `plan` for a fresh
  check. A matching observation later can restore progress. Use
  `show ID` to find the current attempt, written as `JOB.NUMBER`.
- `resolve-lost 7.1` asks the worker to stop that exact uncertain attempt
  and fence it permanently. From a remote client, the request is saved
  for the scheduler to carry out. The job keeps its reservation until the
  worker confirms the fence. Confirmation marks the job lost, and it is
  not retried. Use `show` to check the pending request and `wait` for the
  result.
- Use `resolve-lost 7.1 --force` only if you accept that **the container
  may still be running** and writing outputs. A fresh SSH check must
  establish one of the following.
  - The orchestrator cannot resolve the worker's name, or its TCP
    connection is refused, unreachable or times out on every address. If
    any address would have less than 500 ms to connect, the check stops
    without evidence.
  - TCP connects and OpenSSH reports a changed host key for that exact
    destination host. A missing known-hosts entry does not qualify.
    Investigate a key change separately.
  - SSH authenticates and the probe receives no answer before its
    deadline.

  A timeout proves only that no answer arrived. An unusable local key,
  failed authentication, any reply from the worker or an unclassified
  exit cannot authorize the override. The confirmation prompt names the
  evidence. The orchestrator checks again before committing and refuses
  if the evidence has changed. Both forms of `resolve-lost` accept
  `--yes` to skip the prompt. A forced loss still needs a fresh check,
  and it records the evidence in the job's history. It releases the
  reservation, and the job is not retried. The worker cannot take new
  jobs until it confirms the fence, even if you enroll it again. While
  the fence is pending, the scheduler can still record other jobs' exits
  on that worker.

## More than one machine

**Remote execution is new.** The TLS listener was reviewed
independently and has run once between two real machines, with the
worker reached through Tailscale SSH. That run did not cover OpenSSH
with the forced command, a caller from another Tailscale login or from
a shared or tagged device, a worker that is off the network, or the
desktop app. The automated tests use loopback and stand-ins for SSH and
Tailscale. Start with jobs you can afford to rerun.

The orchestrator owns the queue. A client packages files locally and
connects directly to the orchestrator over HTTPS. Only the orchestrator
connects to workers, over SSH. None of these roles needs a usage sync
peer. The jobs certificate identifies the service even when another
process takes its port. The client checks the certificate and proof of
the private key before sending credentials or job data.

Use only machines and accounts that you trust with your Docker access and
the data you send. **Exactly-once launch and fencing rely on honest
workers.** A lying worker could start a job, claim it refused the launch
and hide the container, and another worker could then run a duplicate. A
false acknowledgement of a stop or fence could leave a job writing
outputs after the queue has released its capacity.

### Orchestrator

Use the `[orchestrator]` settings shown above on one machine. Enable
`[worker]` there only if you also want to run containers on it. Protect
its state directory and keep it out of your source repositories. Install
the same build of Tracti on the orchestrator, worker and client.

Add a `listen` line to the existing `[orchestrator]` table in `jobs.toml`.
Include only addresses the clients need. For example, replace the second
address below with the orchestrator's actual tailnet IP. For a desktop
on this machine alone, keep just the loopback address.

```toml
listen = ["127.0.0.1:7879", "100.100.10.20:7879"]
```

Use literal IP addresses. A bare address uses port 7879, next to the
usual usage port 7878. Put brackets around IPv6 addresses with an
explicit port, as in `[::1]:7879`. Allow the jobs port in the tailnet
policy only for the intended clients. A missing or empty list opens no
jobs port. The server skips malformed addresses and refuses wildcards
such as `0.0.0.0` and `::` unless you set `allow_unspecified_listen = true`.
A wildcard exposes the service on other networks too.

Run the following command privately on the orchestrator before starting
or restarting `tracti serve`.

```sh
tracti jobs token
```

The command creates a bearer token, a private key and a self-signed
certificate on first use. It prints one registration line containing
the bearer and the SHA-256 fingerprint of the entire certificate (the
*pin*). Further runs reuse the same files. Share the line **only with
trusted submitting clients** through a private channel where they can
verify the sender. With an admitted network identity, the bearer grants
access to job submission, logs, outputs and worker administration.
Keep the line out of job files, mounted data, snapshots, worker secret
stores, shell arguments and logs.

For a remote worker, also run `tracti jobs key` on the orchestrator.
It creates or reuses a separate SSH key and prints only its public part.
Keep both private keys on the orchestrator.

When you start `tracti serve`, it opens each available jobs address and
retries a busy or unavailable address every 30 seconds. It reports the
first failure and the eventual bind. If the TLS files are missing or
invalid, it reports the problem once and leaves the jobs ports closed.
Usage and scheduling continue. The server never generates keys.

Each jobs listener accepts TLS 1.3 only and allows 256 simultaneous
connections, up to 32 from one peer address. All loopback addresses
share one allowance. The handshake counts against both limits and has
five seconds to finish. Each request has ten seconds for headers,
including idle time since the previous response, and another ten seconds
for the body. A denial closes the connection.

The server can check up to 48 remote identities at once. Those checks
share a three-second deadline per request for Tailscale status and
WhoIs. They leave queue and worker request slots free for verified
clients. Loopback requests need the bearer and skip the identity lookup.

To replace a disclosed bearer, run `tracti jobs token --rotate` and
register the new line on each trusted client. The pin stays the same.
The server rereads the bearer about every 100 ms and stops accepting a
cached copy once it is one second old. Work already accepted can finish.

The certificate names the fixed service `tracti-jobs.invalid` and lasts
about ten years. The ECDSA P-256 key and certificate are private files
(mode 0600) in `orchestrator/tls/` under the jobs state directory. If
the certificate expires or the pair is lost or needs replacing, stop
`serve`, check the state directory and its permissions, then run
`tracti jobs token --rotate-tls`. The existing bearer must be readable
and valid, even if you also supply `--rotate`. Restart `serve` and register
the new line on every client. Rotation is refused while a listener holds the
identity. It changes the pin and keeps the bearer. If the bearer may
also have leaked, replace both with `tracti jobs token --rotate --rotate-tls`.
Clients with an old pin report a TLS authentication failure. Investigate
any unexpected change with the owner before registering again.

When creating or replacing both credentials, Tracti writes and syncs the
new bearer before it changes the TLS identity. It publishes them
separately. If the command fails after the identity changes, keep
`serve` stopped and fix the reported error.
A directory sync failure means that changes visible now may be lost
in a crash. If the sync after a TLS exchange fails, the previous pair
stays in a private `.tls-…` directory beside `tls/`. Keep it private.
Follow the recovery command in the error message.

- If the old bearer is still in place after a combined rotation, run
  `tracti jobs token --rotate` to replace it. The new pin stays in place.
- If first setup created the identity but left no bearer, run
  `tracti jobs token` to finish setup.
- If the new bearer is already in place or you changed only TLS, run
  `tracti jobs token` to sync the directory and print the current line.

After recovery, restart `serve` and register the line on each trusted client.

Job routes require the token, even over direct loopback. For a request
that does not come over loopback, the calling tailnet device must also
belong to the same Tailscale login as the orchestrator. Shared and tagged
devices are refused. The usage settings `--allow-login` and
`allow_logins` grant no job rights. A job with networking can reach
tailnet services as its worker machine, including this server's usage API
and allocation writes, but it cannot use the job routes without the jobs
token. A local relay that strips proxy headers leaves the token as the
only evidence of who sent a request. A wrong token skips the identity
query, so it may be denied faster than a valid token from a peer that is
not eligible.

### Worker

Set up the worker policy shown above on the machine that runs Docker.
Check which SSH server handles the address you will use. Both setups
run `tracti jobs agent --forced`. By default the agent uses
`~/.config/tracti/jobs.toml` and `~/.local/share/tracti/worker` under the
account's home directory, and it uses `/usr/bin/docker`.

**With OpenSSH**, restrict the orchestrator's dedicated key to the
agent so that the server runs only that command for the key, whatever
the connection asks for. Run this on the worker, replacing the example
with the single public-key line that `jobs key` printed.

```sh
tracti jobs worker authorize 'ssh-ed25519 AAAA… tracti-jobs'
```

If you keep the policy or state elsewhere, pass their absolute paths to
that command with `--config` and `--state`. Inspect the one line it
prints. It starts with `restrict,command=` and pins this installation's
absolute path to `jobs agent --forced`. The worker's owner reviews that
line and adds it to the intended account's `~/.ssh/authorized_keys`.
Tracti never edits that file. Keep this key separate from the keys you
use for sync and interactive access.

Use an OpenSSH server that enforces the forced command and `restrict`.
Disable user-supplied environments (`PermitUserEnvironment no`) and
limit `AcceptEnv` to harmless values. Never accept variables that
override the shell, the loader, search paths or programs.

**With Tailscale SSH**, the tailnet's SSH rules govern access to the
worker account. Tailscale SSH ignores `authorized_keys`. The orchestrator
still needs its local `jobs key` files, but the dedicated key and the
`restrict,command=` line do nothing to confine access here. Check the
tailnet's SSH rules before granting access to this account. Its login
shell finds `tracti` on `PATH` to run `tracti jobs agent --forced`. Check
which installation that selects. The agent uses the default paths above,
even if you specified other paths in an OpenSSH authorization line.

In either setup, protect the worker account.

- Check the login shell and its startup files, including any system hooks
  that run before the forced command. They must be trusted, print nothing
  and not depend on anything the client sends.
- Only the owner or a trusted administrator may be able to change the
  executable, its installation path and every parent directory. The same
  rule applies to shell startup files, policy, state and SSH
  configuration. Keep all of them outside writable job mounts.

The agent clears its environment, uses `/` as its working directory, sets
umask `077` and closes inherited file descriptors above standard error.
These precautions take effect only after the shell has started the agent.

### Enrollment and submission

On a tailnet, use the full tailnet name. A bare short name may resolve
to an address on the local network outside the tailnet. Verify the SSH
host key independently and pin it under the exact destination name in
the orchestrator account's `~/.ssh/known_hosts`. Use a real host name
or address. Worker SSH uses TCP port 22. Jobs ignore SSH configuration
aliases, forwarding and agent identities. Then, from the orchestrator,
enroll the worker and check every enrolled node. The probe takes no node name.

```sh
tracti jobs nodes add build --ssh user@worker.example.ts.net
tracti jobs nodes probe
```

During enrollment and live probes, Tracti reports Tailscale SSH when
all resolved addresses identify one peer advertising SSH host keys.
If it cannot tell, it says nothing about the SSH server. Check the
worker setup yourself. When a connection fails, look for an explanation
of the failure in the command output or in `probe.diagnostic` in the
probe JSON. The address class comes from a fresh lookup and can be
ambiguous if the name has several addresses.

Check the probe's results for reachability, enrollment, protocol, worker
policy and Docker. NVIDIA runtime registration is reported for diagnosis
only. A worker with an incompatible protocol cannot run jobs. If the
reply to a launch is lost, the queue holds the reservation and pauses
placements on that node. Wait for the scheduler's inspection of the
worker to confirm the original container before you consider resolving
the attempt by hand. A failed launch alone never permits a forced loss.

### Client

On the client, register the exact HTTPS URL. Read the full registration
line from a private file or pipe. Include the jobs port explicitly.
An HTTPS URL without a port uses 443. Repeat the command to replace a
saved credential.

```sh
tracti jobs remote add https://queue.example.ts.net:7879 < /private/queue.registration
```

This stores the registration in a file with mode 0600 beside `jobs.toml`, one
file per scheme, host and port. Equivalent spellings of an IPv6 address
share one file. Leave the final dot off DNS names. Keep the directory
private. A crash, or a filesystem that refuses cleanup during a save, can
leave a private `.tracti-jobs-credential-<random>.tmp` file there, and
later saves leave that file alone. If syncing the directory fails after
the file is replaced, the command reports that the new credential is in
place, but a crash could still undo the change. The old shared
`jobs.token` file is ignored. Never put the registration line in an argument.

Old HTTP URLs, bare tokens and missing pins fail before the client
connects. Update the URL and register the full line again. Each request
uses a fresh TLS connection and verifies the same pin, even when
resuming an upload, following logs or retrying a download.

Set `[client] orchestrator` in `jobs.toml` on **client machines**. Leave
it unset on the orchestrator itself, so that you can administer the
local queue there. If you set it on the orchestrator, even
`tracti jobs nodes add` goes through the remote client.

```toml
[client]
orchestrator = "https://queue.example.ts.net:7879"
```

```sh
tracti jobs plan -f job.yaml --node build
tracti jobs submit -f job.yaml --node build --idempotency-key example-001
tracti jobs list
```

`--remote URL` overrides this setting. The CLI and the desktop app both
treat a blank configured URL as unset. Remote commands read only the
`[client]` table. Without a remote URL, the CLI opens the local queue and
validates the host settings. A URL you have not registered fails before
any request is sent. The client connects directly, either to loopback or
to an address that the local Tailscale reports for another device of the
same owner, and it checks the exact address it will dial. Human-readable
output names the orchestrator on stderr.

`run --local`, `worker` (including `worker authorize`), `agent`, `token`,
`key` and `remote add` always run locally, even when a remote URL is
configured. Registering a remote and running remote queue commands need
the config path but not a local worker data directory.

The desktop app shares this file, the endpoint exceptions described next
and the saved credentials. It takes the orchestrator from its `--jobs
URL` flag first, then from Settings › Jobs, then from `[client]
orchestrator`. If all three are empty, the Jobs view stays unconfigured.

Even on the orchestrator, the desktop needs a registered TLS endpoint.
For example, configure `https://127.0.0.1:7879` and paste the whole
registration line in Settings › Jobs › Credential. On the orchestrator
itself you can also register it with
`tracti jobs token | tracti jobs remote add https://127.0.0.1:7879`.
On any other machine, run only `remote add` there, with the line from the
orchestrator on its standard input. Until a line is saved, the Jobs view
shows both commands. Opening Settings only checks the saved file. It does
not contact the orchestrator, Tailscale or DNS.

For each node, the Jobs view shows the age of the stored inventory (or
"clock skew" if its time is more than 5 seconds ahead of this machine's
clock), any diagnostic and the Tailscale SSH notice, as `tracti jobs
nodes` does. When the open job finishes, the view reads the last log
lines. If the log is unavailable, the view retries up to three times
and then keeps the error on screen. Use **Refresh** to try again.
If a worker withholds a log, the view shows that reason in place of
the missing text.

An entry such as `allow_unverified = ["https://queue.example.org:8443"]`
under `[client]` lets the client use ordinary DNS and skips the client's
same-owner network check for that exact URL. TLS, the registered pin,
the bearer and the server's checks still apply. The server must accept
that host name.

Job routes accept a request only with a single Host header naming an IP
literal, `localhost`, the server's host name, its MagicDNS label or the
full name that Tailscale reports while running. Omit the trailing dot
when using a MagicDNS name. If the full name is unknown when the
job routes open, the server retries about every 30 seconds. It accepts
both the full name and its short label as soon as it learns them. The
server keeps the first full name it learns until it restarts, so restart
`tracti serve` after renaming the machine or the tailnet. A different
tailnet's full name with the same label does not match.

Local, loopback and tailnet submissions share one owner, and so share
queue limits and idempotency keys. The queue records the submitting
machine and the connection type for attribution.

An interrupted submission retries with the same key. After a persistent
failure, retry by hand with the same explicit key and unchanged inputs.
A chunk transfer retries the current offset within the same invocation. A
new `fetch` starts over and still verifies sizes and available digests.
The outputs of a running job can change while you download them, so use
the stable outputs of a completed job for reproducible results.

The server handles queue requests separately from calls that wait on
workers, and at most two such calls can wait on one destination at a
time. The client applies these limits to each HTTP operation, including
any automatic retry.

| Operation | Seconds |
| --- | ---: |
| Queue reads, submit, upload, cancel, drain, resume, remove job or node, ordinary loss resolution | 20 |
| Forced loss evidence check or forced resolution | 40 each |
| Probe nodes | 85 |
| Add a node, plan, read logs or outputs, get a manifest | 145 |

Polling and transfers are made of many operations, so they can take
longer. Remote control requests return after the queue commits them, and
the scheduler then completes any pending work on the worker. After an
interrupted, malformed or mismatched reply, the outcome may be unknown
even if the command reported an error. Check `jobs show ID`, `jobs list`
or `jobs nodes` before you retry.

## Locations

`TRACTI_JOBS_CONFIG` overrides the jobs configuration file, which is
normally beside the file named by `TRACTI_CONFIG`
(`$XDG_CONFIG_HOME/tracti/jobs.toml` or `~/.config/tracti/jobs.toml`).
`TRACTI_JOBS_STATE` overrides the state directory, which is normally the
private, owner-only `worker/` beside `TRACTI_DB`
(`~/.local/share/tracti/worker`). Keep the state directory at mode 0700
and its parents under your control. The queue and the archive store live
in `orchestrator/` inside it, so protect these files together. Deleting
the state can erase the worker identity, its enrollment with the
controller, fences, credentials and job history. Usage sync never
transfers job state. See the [developer guide](dev/jobs.md) for recovery
and protocol details.
