# Local CPU jobs on Linux

Run commands in Docker on **one Linux machine**. Both the worker and
scheduler are opt-in. There are no HTTP job routes, SSH nodes or GPU
launches yet. Use the local CLI as the same Unix user for all steps.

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
The scheduler starts alongside it when enabled. A missing, unreadable or
invalid jobs configuration produces one jobs diagnostic. Usage stays
available. If a foreground run owns the queue, the server keeps trying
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
tracti jobs list
tracti jobs show 1
tracti jobs logs 1 --follow
tracti jobs wait 1
tracti jobs fetch 1 --to results
```

Use the job ID returned by submit. `plan` packages locally and shows
the resolved input, hashes, eligible nodes and exclusion reasons. It
makes no reservation or upload. Before uploading, `submit` checks your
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

`list` shows state, node, exit code and pending reason. `show ID` adds
attempts, recent events, inputs and collection status. Use `show ID --json`
for the full detail. `logs ID` reads retained logs.
Add `--follow` to poll until terminal. Docker rotates logs, so offsets
can shift. `cancel ID` cancels a queued job immediately or requests a
fenced stop. `wait ID` polls without driving the queue. Both `wait` and
`run` return the container status. Cancellation returns 130, launch
failure without a container exit returns 125 and a resolved loss returns
126. An OOM with exit code zero returns 137. Check the job state to
distinguish a container that returned the same number.

Out-of-memory detection is best effort. Docker can publish the flag
late or miss it. For exit 137 without the flag, the worker checks for
an OOM event for that container, then rechecks the flag if needed. The same code can result from
a forced stop. Without positive evidence, `show` reports `OOM unknown`.
In JSON, `oom_evidence` is `inspect`, `event` or `unknown`. The legacy
`oom` boolean is true for a confirmed OOM. False is inconclusive.

All commands except the protocol endpoint support `--json`. The CLI
prints the API response. `logs` emits one compact JSON object per chunk
with base64 bytes. `run --json` streams logs on stderr and prints the
final job detail on stdout. Successful removals print JSON `null`.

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
Collection runs while the scheduler is active. `rm ID` requests immediate
collection and removes a finished job. Its ID and key stay reserved.
If output cleanup fails, `show` reports the failure and the scheduler
retries. Fix the filesystem problem, then repeat `rm` if needed. If a
container disappears, cleanup requires a recorded exit or a worker fence.
The queue keeps job details until the worker confirms cleanup.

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
- `nodes remove NODE` removes the route once reservations and pending fences
  clear. Fetch or remove finished jobs first. Re-enroll the same worker to
  manage retained outputs again. Removing a route preserves ownership.
- A missing, unconfirmed or ambiguous launch blocks placement on the node.
  A matching later observation can restore progress. Use `show ID` to find
  the current attempt, written as `JOB.NUMBER`.
- `resolve-lost 7.1` asks the worker to stop and permanently fence that
  exact uncertain attempt. An acknowledgement marks the job lost without
  retry. `resolve-lost 7.1 --force` requires a demonstrably unreachable
  worker. It gives up proof of termination. Execution and output writes
  may continue. The job is marked lost and the node stays blocked until
  a future fence succeeds. A timeout, refusal or invalid response cannot
  authorize this override. Both variants ask for confirmation unless
  given `--yes`.

Prefix each command above with `tracti jobs`. Remote commands are unavailable.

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
