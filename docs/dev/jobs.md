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
  with `none` to disable it. Grace is in seconds and defaults to 30.
  Named volumes default to read-only. Targets and the output directory
  (default `/outputs`) are absolute container paths and must be disjoint
  from one another, `/work` and `/run/secrets`.
- All ordinary fields, including argv and `env`, are public job metadata.
  `secrets` contains only variable names. A mapping, assignment or path is
  invalid. The worker would supply values locally. The environment type
  rejects common credential keys and prefixes at construction, and a name
  may not appear in both fields. These checks cannot recognize arbitrary
  secrets disguised as ordinary strings. Never put credentials in public
  fields. YAML errors omit scalar values.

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
has its own append-only `MIGRATIONS`, SQLite `user_version`, foreign keys,
immediate transactions and `synchronous=FULL`. It never syncs. The queue
row binds the controller and stores project cursors and a request generation.
`jobs` enforces uniqueness of (submitter, key). `attempts` holds one immutable
reservation per dispatched job in v1. `events` orders observations by
sequence and `nodes` persists enrollment, drain state and contact metadata.
Times are UTC milliseconds. Source bytes, log chunks and resolved secret
values have no storage column.

The job and attempt transition functions reject every edge outside this
table, including self transitions. A repeated observation needs no transition.

| From | Allowed destinations |
| --- | --- |
| Queued (job only) | Dispatching, cancelled |
| Dispatching | Running, uncertain, cancel requested, succeeded, failed |
| Running | Uncertain, cancel requested, succeeded, failed |
| Uncertain | Running, cancel requested, succeeded, failed |
| Cancel requested | Cancelled, or uncertain on a lost stop reply (attempt only) |
| Cancelled, succeeded, failed | None |

One scheduler drives `tick`. API calls may run concurrently. Each tick
retries pending stops, inspects workers including exited containers,
reconciles outstanding attempts and chooses placements in stable order.
It commits all new attempts and reservations **before sending a launch**.
No database transaction or orchestrator lock spans a worker call.
A reply is applied only while that dispatch is still current.

- Identity includes node, attempt, deterministic name
  `tracti-<job>-a<attempt>`, digest and reservation. Conflicting or orphan
  inventory blocks the node. Adopt a matching running or exited container.
  A zero exit without OOM succeeds. Other exits fail. An authoritative
  fenced refusal of policy, resources or a missing artifact fails the attempt.
- A lost launch reply, unavailable worker, missing container or creation
  without a confirmed start leaves the attempt uncertain. Keep the
  reservation. Never create a replacement or retry a launch on a guess.
  Even a crash after the reservation commit but before the send can require
  explicit cancellation. Absence alone never proves the script did not run.
- Queued cancellation completes locally. Otherwise commit cancel intent
  first, then issue stop. The job stays cancel requested across an
  uncertain stop. Only a matching stop acknowledgement completes it and
  releases capacity. A delayed launch cannot undo the worker's stop fence.
  An accepted container that vanished without exit evidence remains
  unresolved. A node with outstanding reservations cannot be removed.

## Admission and ordering

`WorkerPolicy` defaults off. The worker owns the CPU and memory pool, host
reserve, exact image allowlist, logical volumes and GPU UUIDs. An empty
image allowlist admits nothing. The capabilities reply omits local paths.
Draining blocks new placements and leaves existing jobs under observation.
External pressure pauses admission. The fake never changes outside work.

The scheduler plans with `admit`. The worker repeats admission against fresh
evidence under its launch lock. All three inequalities must hold together.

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
drain counts later placements on those nodes as bypasses. At the limit it
keeps its turn in its class and prevents further bypass there. Impossible
requests do not hold up the queue. Caps apply per submitter across projects.
Count dispatching, running, uncertain and cancelling attempts toward the
running cap. Every queued job has a pending reason, initially `awaiting_tick`.

## Worker protocol

`JOBS_AGENT_PROTOCOL` is 1, independent of usage sync. Every request carries
the protocol, request id and controller id. Replies echo protocol and
request id. Bound a serialized JSON frame to 1 MiB, a log or upload chunk
to 64 KiB, an artifact to 50 MiB and a wait to 5 seconds. Fail an oversized
inventory as a whole. A future transport must enforce bounds before decoding.

- Hello reports capabilities. Enrollment binds one controller. Removing a
  routing entry never transfers ownership.
- Launch verifies the spec digest, policy, artifact presence and reservation.
  Admission, create and start share the worker lock with stop. Launch returns
  evidence and the container observation. A replay cannot restart an exited
  or collected attempt.
- Inspect returns all owned containers. Wait returns an observation within
  its bound. Stop fences the attempt even if the launch has yet to arrive.
  The fake keeps these records in memory across orchestrator reopens. A real
  worker will need durable local records across worker restarts.
- Logs use byte offset and limit. Presence and sequential artifact chunks
  use SHA-256, verified at the final chunk. Tests can stage artifacts directly
  at the fake. Collection acknowledges a retained exited container after the
  caller has durably recorded its outcome. Retention scheduling, artifact
  storage and actual log streaming are future driver work.

The synthetic tests in `crates/tracti-jobs/tests` exercise these contracts,
including separate SQLite connections, crash boundaries, cancellation
during launch, missing evidence and delayed delivery.
