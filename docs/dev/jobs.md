# Compute job contracts

**Nothing runs yet. No command reaches the scheduler or a worker.**
`tracti schema` prints the new types. There are no HTTP handlers, execution
drivers, configuration sections or UI changes. The only implementation of
`Worker` is an in-memory fake. Tests supply the clock, worker map and database
directory.

`tracti_model::jobs` owns the types and reserved paths. Job interfaces go
through `JobsApi`. The queue has a different authority and lifetime from
usage. A client can keep its local usage backend when jobs eventually have
a remote client.

## Inputs and identity

`tracti_jobs::parse_yaml` deserializes one strict `JobSpec`. Unknown fields
fail even inside a source, resource request, placement or volume. Structural
errors report the field and location when available. `JobSpec::validate`
collects semantic errors in one `InvalidArgument` with field paths.

- Supply a name, image, nonempty command argv, positive integer CPU count
  and memory. Sizes are bytes on the wire. Integer binary units such as
  `512MiB` and `8Gi` are accepted on input. Shared memory defaults to
  `min(memory / 4, 2 GiB)` and must be positive and below memory.
- Source defaults to `worktree`. Only that mode accepts an explicit list of
  relative untracked paths. Both `worktree` and `head` require a snapshot
  description at submission, with a lowercase SHA-256, commit and dirty
  flag. `head` must be clean. Image-only jobs use `none` and omit the artifact.
  No snapshots are read or built here.
- Empty placement allows any enrolled node. Network defaults to `on`,
  with `none` to disable it. Grace defaults to 30 seconds and accepts
  0 through 300 seconds inclusive.
  Named volumes default to read-only. Targets and the output directory
  (default `/outputs`) are absolute container paths and must be disjoint
  from one another, `/work` and `/run/secrets`.
- All ordinary fields, including argv and `env`, are public job metadata.
  `secrets` contains only variable names. A mapping, assignment or path is
  invalid. The worker would supply values locally. The environment type
  checks specific credential names and suffixes such as `HF_TOKEN`,
  `*_API_KEY` and `*_PASSWORD`, plus known credential value prefixes.
  `PAD_TOKEN_ID`, `TOKEN_BUDGET` and `CACHE_KEY` are valid. A credential
  error identifies the variable and directs the caller to `secrets`.
  YAML errors omit scalar values. A name may not appear in both fields.
  These checks cannot recognize arbitrary secrets disguised as ordinary
  strings. Never put credentials in public fields.

`SubmitJob` includes submitter, machine, project, tags, session, Rex pane,
an idempotency key and the optional artifact. The in-process caller supplies
identity. A future authenticated service must bind it. Resolution inherits
the context project when absent, merges tags and fills shared memory.
For the v1 digest, sort and deduplicate tags, nodes and includes, sort
secret names and sort volumes by target. Keep argv order and use the sorted
environment map. Hash compact Serde JSON of `[spec, artifact]` in model field
order with SHA-256. Changing the source digest changes job identity.
Session and machine attribution stay with the first accepted submission.

`plan` inspects inventories and returns the resolved input, digest and
current resource candidates. It makes no reservation and skips queue
ordering, caps and artifact staging. `submit` checks the caller's key
before its queue cap. An identical digest returns the existing job in its
current state. A different digest under the same key fails.

## Durable state and transitions

`Orchestrator::open` uses `jobs.db` in the supplied directory. The queue
has its own append-only migrations, SQLite `user_version`, foreign keys, WAL and
`synchronous=FULL`. Writes use immediate transactions. Read-only operations
use deferred transactions on the same connection. It never syncs.

The queue row binds the controller and stores project cursors and a request
generation. `jobs` enforces uniqueness of (submitter, key). `attempts` is
keyed by (job, number), starting at 1. Each attempt keeps its immutable
reservation and any refusal reason. Only the latest attempt of an active
job holds capacity. `events` orders observations by sequence. `nodes`
persists enrollment, destination, command, drain state and contact metadata.
Times are UTC milliseconds. Source bytes, log chunks, output files and
resolved secret values have no storage column.

The job and attempt transition functions reject every edge outside this
table, including self transitions. A repeated observation needs no transition.

| From | Allowed destinations |
| --- | --- |
| Queued (job only) | Dispatching, cancelled |
| Dispatching | Running, uncertain, cancel requested, succeeded, failed, queued (job only after a fenced capacity refusal) |
| Running | Uncertain, cancel requested, succeeded, failed |
| Uncertain | Running, cancel requested, succeeded, failed, manually lost |
| Cancel requested | Cancelled, uncertain (attempt only after an unconfirmed stop), manually lost (job only with an uncertain attempt) |
| Cancelled, succeeded, failed, manually lost | None |

One scheduler drives `tick`. An overlapping tick on the same orchestrator
returns `Unavailable`. Only ticks take this lock. API calls can proceed
during worker exchanges. No database transaction or connection lock spans
a worker call. Each tick retries pending stops, inspects workers including
exited containers, reconciles outstanding attempts and chooses placements
in stable order. It commits all new attempts and reservations **before
sending a launch**. A reply applies only to its current dispatch.

- Identity includes node, attempt, deterministic name
  `tracti-<job>-a<attempt>`, digest and reservation. Conflicting or orphan
  inventory blocks the node. Adopt a matching running or exited container.
  A zero exit without OOM succeeds. Other exits fail.
- A worker refusal under the launch lock fences that attempt against later
  delivery. A capacity refusal (pressure, CPU or memory pool, free memory,
  GPU busy or GPU evidence) fails the attempt and returns the job to the
  queue with that reason. The next dispatch uses the next number.
  `max_launch_refusals` bounds these requeues per job. Zero fails the job
  on the first refusal, and a bound of N fails it on refusal N+1. Disabled,
  policy and missing artifact refusals fail the job immediately. There is
  no user-facing `retries` option.
- A lost launch reply, unavailable worker, missing container or creation
  without a confirmed start leaves the attempt uncertain. Keep the
  reservation. Never create a replacement or repeat the launch on a guess.
  Both `plan` and `tick` exclude a node while any attempt there remains
  uncertain, including an attempt whose job has a pending cancellation.
  Node responses show this block even when draining or resuming. A tick
  can reconcile uncertainty from a matching start or exit when there is
  no pending cancellation.
- Queued cancellation completes locally. Otherwise commit cancel intent
  first, then issue stop. A matching stop acknowledgement completes
  cancellation and releases capacity. A delayed launch cannot undo the
  worker's stop fence. An unconfirmed stop leaves the job cancel requested
  and its attempt uncertain. An accepted container that vanished without
  exit evidence remains unresolved. A node with outstanding reservations
  cannot be removed.
- Both planning and scheduling read the latest event sequence before
  inspection. A matching running container for an attempt cancelled after
  that boundary can be a stale observation. Ignore it for this inspection.
  A later snapshot still showing it running conflicts. No exception applies
  to other terminal states, duplicates or mismatched identities.

### Owner resolution

`JobsApi::resolve_lost(AttemptId)` reserves the owner-only route
`POST /v1/jobs/{id}/attempts/{number}/resolve-lost`. The in-process caller
is trusted. A future service must enforce ownership. Before resolving, the
owner must independently rule out further execution, including delayed
launches. This operation sends no stop and establishes no worker fence.
It accepts only the exact current uncertain attempt. It records
`manually_lost` on the job and attempt and appends the event, releasing
the reservation in the same transaction. This terminal decision is never
automatic and never causes a retry.

## Admission and ordering

`WorkerPolicy` defaults off. The worker owns the CPU and memory pool, host
reserve, exact image allowlist, logical volumes and GPU UUIDs. An empty
image allowlist admits nothing. The capabilities reply omits local paths.
Draining blocks new placements and leaves existing jobs under observation.
External pressure pauses admission. The fake never changes outside work.

The scheduler selects devices with `admit`. Under its launch lock the
worker checks the exact reservation against the request, policy, pool,
other reservations and fresh evidence. CPU and memory must match the
request. The requested number of distinct authorized GPU UUIDs must pass
individually, even if other devices are free. The worker never selects
substitutes. All three inequalities must hold together.

```
new_cpu + sum(held_cpu) <= pool_cpu
new_memory + sum(held_limits) <= pool_memory
new_memory + reserve + sum(max(0, held_limit - resident)) <= free_now
```

Use zero resident credit for pending starts or missing attribution.
In the 16 GiB regression, 5 GiB outside use and 1 GiB resident leave
10 GiB free. A new 6 GiB request, 2 GiB reserve and 7 GiB remaining
growth require 15 GiB. Admission fails even if the managed limits fit.
CPU burst only relaxes the future CPU ceiling. It still reserves the
requested CPUs. GPUs default to zero. Each selected UUID must have unique
evidence of a usable NVIDIA runtime, no outside CUDA process, a free VRAM
reading meeting the minimum and no existing reservation. VRAM is a filter.

Order classes high, normal (default), low, idle. Rotate lexicographically
among projects after the last dispatch in each class, oldest job id first
within each project. A skipped job that could fit after existing reservations
drain counts later placements on those nodes as bypasses. At the positive
`bypass_limit` it keeps its turn in its class and prevents further bypass
there. The drain estimate adds back managed resident memory up to the
reservation and discounts low free VRAM only on GPUs with managed holders
and a known reading. Total VRAM is unknown, so this estimate can be
optimistic. Placement and launch always enforce the actual minimum.

Caps apply per submitter across projects. Count dispatching, running,
uncertain and cancelling attempts toward the running cap. Every queued
job has a pending reason, initially `awaiting_tick`. An eligible node added
after the inspection also yields `awaiting_tick`. When several nodes fail,
a capacity constraint on an eligible node takes precedence over policy,
draining, unreachability or no eligible node. Ties keep the first reason
in node name order.

## Worker protocol

`JOBS_AGENT_PROTOCOL` is 1, independent of usage sync. Every request carries
the protocol, request id and controller id. Replies echo protocol and
request id. A serialized JSON frame is at most 1 MiB. Malformed and
oversized frames are protocol errors. Fail an oversized inventory or
manifest as a whole. A future transport must check the frame size before
decoding. Log, artifact and output byte fields use standard padded base64
strings. The 64 KiB chunk limit and 50 MiB artifact limit apply to decoded
bytes. Offsets, file sizes and digests also refer to the original bytes.

- Hello reports capabilities, including whether the worker is enabled.
  Enrollment binds one controller. A disabled worker refuses enrollment and
  new launches. Its enrolled controller can still inspect, wait, stop, read
  logs and outputs, transfer artifacts and collect.
- `JobsApi::add_node` accepts a `JobNodeInput` with `name`, SSH destination
  `ssh` and optional `command`. Adding the same mapping is idempotent.
  A different mapping under an existing name is rejected. This phase
  uses injected workers by name and executes no command. Removing a
  routing entry never transfers ownership.
- Launch verifies the spec digest, policy, artifact presence and reservation.
  Admission, create and start share the worker lock with stop. Launch returns
  evidence and the container observation. A replay cannot restart an exited
  or collected attempt.
- Inspect returns all owned containers. Wait accepts at most 5 seconds.
  Stop accepts at most 300 seconds of grace and fences the attempt even if
  the launch has yet to arrive. The fake keeps these records in memory
  across orchestrator reopens. A real worker will need durable local records
  across worker restarts.
- Logs use a flat query, e.g. `GET /v1/jobs/7/logs?attempt=2&offset=0&limit=4096`.
  The worker receives the full attempt id. Log and output reads take a byte
  offset and a limit from 1 through 65536. Replies return bytes, the next
  offset and an end-of-file flag.
- Artifact presence and sequential upload chunks use SHA-256, verified at
  the final chunk. Tests can stage artifacts directly at the fake.
- `OutputManifest` lists an attempt's files by relative path, size and
  SHA-256. `ReadOutput` reads one bounded chunk by attempt and relative
  path. A bulk transport may replace chunk reads later.
- Collect acknowledges a retained exited container after the caller has
  durably recorded its outcome. Collect, Wait and Logs on missing or
  already collected attempts return `not_found` without changing state.
  Missing outputs also return `not_found`. Retention scheduling, artifact
  storage and actual log streaming are future driver work.

The synthetic tests in `crates/tracti-jobs/tests` exercise these contracts,
including separate SQLite connections, crash boundaries, cancellation
during launch, missing evidence and delayed delivery.
