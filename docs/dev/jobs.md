# Compute job contracts

[CPU jobs](../jobs.md) support local execution and an opt-in remote
candidate on Linux. The worker and scheduler are independently opt-in.
The dedicated TLS listener has been reviewed independently and has run
once between two real machines, with the worker reached through
Tailscale SSH. See [Qualification boundary](#qualification-boundary)
for what that run did not cover.
GPU launches remain out of scope. `tracti_model::jobs`
owns the API types and paths. `tracti schema` includes job, output, artifact
and protocol types. Job interfaces use `JobsApi`, independently of
`TractiApi`, usage sync and the usage engine.

## Local scheduler and transport

Local queue commands open `LocalJobs`. Both sides parse the same
strict `jobs.toml`. The `[orchestrator]` table supplies `OrchestratorSettings`
plus `enabled`, `tick_ms`, `retention_secs`, `listen` and
`allow_unspecified_listen`. A queue needs an explicit controller id.
`enabled` controls scheduling. Publication also needs jobs addresses
and a valid TLS identity. Opening a client, reading and enqueueing never
acquire the scheduling lock. A route with `ssh = "local"` and no command
represents the local worker. Production also accepts validated SSH
destinations on TCP port 22. Custom commands are refused.
The injectable worker map remains available for contract tests.

The controller uses `orchestrator/` under the private worker state root,
alongside the worker journal. This keeps the database and snapshot store
inside the worker's protected mount boundary. `jobs.db` and `snapshots/`
are local only. Neither the CLI nor the agent opens the usage database
for job commands.

On Linux the CLI gives `serve_with_jobs` a startup callback.
After the usage listeners bind, a companion thread loads the settings
and opens the queue independently of HTTP startup. Missing or disabled
settings create no queue and produce no jobs diagnostic. Unreadable or
invalid settings produce one diagnostic. Job requests use a separate
handle. Open both handles before publishing the listener. If SQLite
reports a busy or locked database, return `Unavailable`. During startup,
log this once and retry after 500 ms until success or shutdown.

If another scheduler holds the lock, the companion can publish with a
standby handle. Check ownership every 500 ms even after publication.
Reap a finished scheduler thread and retry ownership with a fresh queue.
The companion holds the publication guard. On exit, dropping it stops
the jobs listeners even if usage keeps running.

The scheduler holds a separate exclusive lock on
`orchestrator/scheduler.ready` while healthy. Exit, panic or two consecutive
failed ticks release it. A good tick or takeover restores readiness.
A single failure or a slow tick leaves readiness unchanged. Serving handles
check readiness at preflight and inside the submission transaction.
Without a ready scheduler, new submissions return `Unavailable`. Existing
keys still undergo digest and tombstone checks. Reads, cancellation and
local enqueueing without a server remain available.

The owner ticks immediately, then every `tick_ms` (default two seconds)
or on a local queue change. Clients send nonblocking empty Unix datagrams
to `orchestrator/wake.sock` inside the private directory. A pinned
`/proc/self/fd` alias handles long paths. The owner can replace a stale
socket, drains a bounded batch of hints at once and falls back to periodic
ticks when binding fails. No hint carries job data or authority.
Failed ticks log a fixed diagnostic and back off from 250 ms to 30 seconds.

On shutdown the jobs runtime stops accepts and bind retries, cancels
pending handshakes and interrupts body reads. It gives all jobs connections
one shared two-second drain budget, then drops the task sets. The companion
receives the same stop signal and has up to two seconds to exit, including
startup. Stop also closes admission to status and WhoIs lookups and
terminates their active process groups. A request may already have
committed when its connection closes.

Usage always drains to completion. Even with jobs published, join the
usage scanner, sampler and any pull task before
the existing two-second runtime shutdown. The jobs deadline applies only
to connection draining. The server always runs an initial incremental
scan, even with the CLI's `--no-scan` flag. The scan can hold the engine
lock while the sampler waits for it. A fresh usage database and a large
log history can make that work much slower than a subsequent start,
especially on a debug build. Allow for that work separately from the
jobs shutdown waits. Dropping the runtime closes remaining connections.

A queued stop message wakes the companion even if
it has yet to start waiting. The companion, scheduler and jobs HTTP
handle share one `JobShutdown`. CLI hosts wake the scheduler and
allow up to one second for its thread to finish. A detached scheduler
retains the queue lock while its thread or background worker operations remain
active. A standalone
`SchedulerHost` joins its thread on drop. The next owner recovers any
interrupted tick as after a crash. Pending jobs need another owner.
Restart the scheduler after upgrading the binary.

`run --local` pins placement and drives the entire queue while it owns
the lock. When another scheduler owns it, a standby connection checks
for release as the client polls. This also handles two overlapping
foreground runs. Ctrl-C sets a flag for the client to request cancellation.
Keep the host while retrying transient cancellation errors. As soon as the
followed job reaches a terminal state, request scheduler shutdown before
draining the final logs on the separate client connection. During that
drain, Ctrl-C stops the client transport and wakes any retry delay. Warn
if interrupted before EOF and keep the completed result. `wait` and
`logs --follow` only poll.

`ProcessWorker` spawns the current executable as `jobs agent` for each
exchange, in its own process group. The scheduler and SQLite descriptors
are close-on-exec. Stderr is discarded. Nonblocking writes and reads share
one deadline. Stdin closes after the request. Require exactly one bounded
newline-terminated response, matching protocol and request id, EOF and a
successful exit. Local frame rejection precedes delivery. Spawn failure
returns `Unreachable`. A setup error, deadline or shutdown before the first
successful write returns `NotSent`. Both prove non-delivery for Launch.
After a single byte, a stall, partial line, malformed or oversized reply,
interruption or abnormal exit gives `Lost`. Shutdown can race a write.
Classify delivery by the write result. Kill the owned process group on
interruption, timeout or pipe failure and reap the leader in the background.

Local agent and SSH spawns register the process group under the same
lock that closes admission and sends SIGKILL at shutdown. This includes
probes and idle, reusable SSH sessions. No SQLite check or pipe I/O holds
the lock. A blocked exchange cannot keep its group alive by missing a
poll. Check leader exit with `waitid(WNOWAIT)`, terminate remaining group
members and remove the registration before reaping can free the PID.
CLI queue commands also stop their transport before returning. Remote
workers and container operations can outlive a disconnected transport.
On restart inspect durable dispatches and replay any unacknowledged
upload ranges against the same digest.

Jobs commands share one reaper per process. Reserve one of 128 slots
before spawning, including live children and those still awaiting reap.
If the thread cannot start or the slots are full, refuse to spawn. The
reaper polls outstanding children with `try_wait` every 10 ms. Only
`Ok(None)` retains a slot. Exit or a wait error releases it. The Docker
daemon may already have received an operation.
Allow 180 seconds for Launch, 120 plus grace for Stop/Fence, 60 plus
the requested wait for Wait, 120 for Inspect, Collect, Logs and final
artifact chunks, and 60 for other requests.

## Job HTTP API

The original Axum usage router and graceful shutdown apply throughout
startup, scheduling, publication and shutdown. A jobs path on any
`serve --listen` address gets the ordinary unknown-path response. There
is no socket handoff. Job clients and the desktop use a separate HTTPS
endpoint, even on loopback. The local CLI can still open the queue directly.

On Linux the enabled companion passes the serving handle, TLS identity
and validated addresses to a separate task over a one-shot channel.
`[orchestrator] listen` defaults to an empty list. Use literal addresses,
for example `listen = ["127.0.0.1:7879", "[::1]:7879"]`. A bare IP gets
7879, an unprivileged port adjacent to the usual usage port 7878. The
server skips malformed addresses and unspecified addresses (including
IPv4-mapped zero) individually. `allow_unspecified_listen = true` permits
the latter. Convert IPv4-mapped IPv6 addresses to IPv4 before dropping
duplicates. Preserve native IPv6 scope and distinct loopback addresses.
Each distinct address binds independently and retries bind
failures every 30 seconds until successful or stopped. Report the first
failure and the successful bind once each. A missing or invalid TLS
identity produces one diagnostic and no jobs sockets. Usage and scheduling
continue. A missing bearer denies requests even with a working identity.

Only the owner's `tracti jobs token` provisions the TLS identity. Generate
a self-signed ECDSA P-256 certificate with server authentication usage,
DNS SAN and common name `tracti-jobs.invalid`. Validity starts five minutes
before generation and ends 3,650 days after generation. The fixed name
allows one identity to serve several literal addresses and DNS aliases.

Serialize publication with an exclusive lock on the private orchestrator
directory. Stage `key.der` (PKCS#8) and `cert.der` (leaf DER) together
in a fresh mode 0700 directory. Require owner-only regular files with
mode 0600 and one link, disallow symlinks, limit reads to 16 KiB each,
and validate certificate and key together. The signing key must support
the ECDSA P-256/SHA-256 scheme. Sync both files and the
directory, atomically rename it to `orchestrator/tls` without replacement
and sync the parent. Ignore any unpublished directory left by a crash.
The next explicit token command creates a missing pair. A broken published
pair requires repair or explicit replacement.

Loading takes a shared parent lock until the reader holds a shared
lock on the published directory. Keep that second lock for the listener
lifetime, including retries and drain. `jobs token --rotate-tls` first
reads and validates the existing bearer, even with `--rotate`. It requires
a nonblocking exclusive lock on the old directory and uses atomic
directory exchange. Stop serving before rotation, then restart and
register the new line on every client. This changes the pin independently
of bearer rotation. Neither the listener nor the scheduler creates keys.

On each jobs listener acquire both slots immediately on TCP accept,
before spawning. Allow **256 concurrent connections** and **32 per peer
IP**. Canonicalize IPv4-mapped addresses and pool loopback addresses
together. Excess sockets close before TLS. Hold the slots throughout the
five-second handshake deadline and until the connection closes. Pass the
original TCP peer to the router. Hyper's ten-second header deadline also
covers idle keep-alive between requests. Give the body ten seconds from
headers, including time spent on admission. Never buffer it before
authentication. Independent peers can still exhaust the global cap.

All paths below are relative to `/v1/jobs`. The model owns the constants.
Responses are the corresponding `JobsApi` results in JSON with the usual
`ApiError` mapping. Unit returns JSON `null`. POST and PUT require
`application/json`. The client sends `null` for actions without input.

| Method | Suffix | Input | JobsApi |
| --- | --- | --- | --- |
| GET | empty | optional `JobListQuery` | `list_filtered` (default `list`) |
| GET | `/stats` | optional `JobStatsQuery` | `stats` |
| POST | empty | `SubmitJob` | `submit_screened` |
| POST | `/plan` | `SubmitJob` | `plan` |
| POST | `/preflight` | `SubmitJob` | `preflight` |
| PUT | `/artifact` | `ArtifactChunk` | `put_screened` |
| GET | `/{id}` | | `get` |
| DELETE | `/{id}` | | `remove` |
| POST | `/{id}/cancel` | | `cancel` |
| POST | `/{id}/attempts/{number}/resolve-lost` | | `resolve_lost` |
| POST | `/{id}/attempts/{number}/loss-evidence` | | `loss_evidence` |
| POST | `/{id}/attempts/{number}/force-resolve-lost` | `LossEvidence` or `null` | `confirm_loss` or `force_resolve_lost` |
| GET | `/{id}/logs` | flat `LogQuery` | `logs` |
| GET | `/{id}/attempts/{number}/outputs` | | `output_manifest` |
| GET | `/{id}/attempts/{number}/output` | flat `OutputQuery` | `read_output` |
| GET | `/nodes` | | `nodes` |
| POST | `/probe-nodes` | | `probe_nodes` |
| PUT | `/nodes/{name}` | matching `JobNodeInput` | `add_node` |
| DELETE | `/nodes/{name}` | | `remove_node` |
| POST | `/nodes/{name}/drain` | | `drain` |
| POST | `/nodes/{name}/resume` | | `resume` |

Enabled jobs paths enter a common handler for every verb. HEAD uses
the GET checks and suppresses the response body. Unsupported methods
get the usual denial. Unknown paths on the jobs listener return 404 and close.

### Queue reads

List and stats use the existing authenticated queue permits and deadlines.
Neither contacts a worker. For example,
`GET /v1/jobs?states=running&states=queued&newest_first=true` filters
before returning rows. A single SQL statement selects the matching IDs and
the last attempt for each. `finished_limit` caps only terminal jobs by
the time of the first terminal queue event, breaking ties by
descending ID. Ordering defaults to ID ascending. Newest first orders by
submission time and then ID, both descending.

The result remains a JSON array of `Job`. A list row adds `summary` with
the last `Attempt`, including its reservation, start and exit evidence,
the job's finish time and outstanding cancellation, removal and resolution
intent. The existing `pending` gives the wait reason. Clients accept absent
summaries, apply filters locally if an old server ignores the query and
use submission time if finish time is unavailable. They reject duplicate
IDs, last attempts with a different job or digest or a zero number, and
resolution references other than the last attempt.

`JobNode.capacity` records the CPU and memory pool and the union of observed
and permitted GPU UUIDs from the last successful inventory. Names are
optional. Only `in_pool` GPUs count toward scheduling capacity. The locked
CPU-only agent skips device probes. `reserved` sums active reservations
by worker identity, including uncertain holds. `fence_pending` distinguishes
an outstanding fence even when the legacy block is `inventory_conflict`.
All additions default to absent or false on old responses.

### Who can use it

Reject browser origins, unrecognized hosts and proxy markers, including
forwarded and Tailscale user headers. Require exactly one Host. Match
`localhost`, IP literals (bracket IPv6), an exact local host name, the
local MagicDNS label or the full `Self.DNSName`. Read bounded Tailscale
status at publication. Only use a full name from a running backend with
no empty labels. Strip one final dot from the reported name and reject
a trailing dot in the Host header. The usage server's startup tailnet
label does not enter the jobs list. While the name is unknown, the
credential thread retries at least 30 seconds after the previous lookup
finishes. It keeps refreshing the token while polling status. Shutdown
closes lookup admission and kills active lookup process groups. On Linux
and macOS, even a normal exit triggers group cleanup before reaping the
leader.
Keep the first full name in memory until restart. Match both that name
and its first label, including when learned on a retry. Host checks
never perform a lookup. Ignore case and allow an optional decimal port.
A short label alone cannot authorize another tailnet's full name.
The usage browser guard retains its original rules. Require exactly one
`Authorization: Bearer …` header. The companion loads the token before
publication. A dedicated thread rereads it at 100 ms intervals outside
the comparison lock. A failed read clears the token and a sample aged
one second expires even if the next read stalls. Compare all 64 bytes
in memory in constant time before admission and again after identity and
body collection. Rotation does not revoke a call already dispatched.

Only a matching credential can start an owner check. Allow up to 48
concurrent checks on dedicated threads. Each check keeps its slot
through disconnect until it returns. Loopback needs no lookup slot.
Only a verified owner can take a request permit. Reserve 32 for queue
operations and a separate 16 for plan, node enrollment and probe, logs,
manifests, output reads and both forced-loss checks. Limit these worker
exchanges to two per destination on the HTTP handle. Fleet reads take
a slot for each destination while querying it. A busy destination alone
appears as `unreachable` in plan exclusions and probe results. Other
workers can still answer. Refuse excess individual calls and exhausted
request pools with 503. The scheduler uses independent per-worker paths.
No request reaches the blocking pool used for usage until authentication succeeds.
Limit the body to ten seconds and 1 MiB. Run decoding, synchronous
dispatch and encoding on the blocking pool.

Only direct loopback or the owner of the local tailnet node qualifies.
Never consult usage `allow_logins`. For remote callers compare Tailscale
status and WhoIs for the socket IP. Require agreement on the nonzero
owner id, login, peer address and DNS name. Reject shared and tagged
identities. Missing evidence denies access. A successful identity is
reusable for GET and HEAD for ten seconds. Check each POST, PUT and
DELETE afresh, including `probe_nodes`. `nodes` uses stored data alone.
For jobs only, `tracti-tailnet` limits CLI stdout to 4 MiB per command,
discards stderr and gives status and WhoIs a shared three-second
deadline. On Unix terminate the owned process group on failure or timeout.
Usage and peer discovery keep the engine's original Tailscale calls.

Access failures share a generic 403. A wrong bearer skips WhoIs, so a
correct bearer from an ineligible peer can have a longer response time.
A relay that appears on loopback and strips proxy headers leaves the
bearer as the sole evidence. Do not expose such a relay. Count failed
credential attempts by the same canonical address as the connection
limit, including a single key for all loopback peers. Use 60-second
windows, keeping at most 4096 records. After 16 failures delay further
credential denials by 100 ms, with up to 32 delayed responses across
addresses. Further denials return immediately. Close on every denial, including early
failures, unknown paths and 5xx responses. A correct credential
never consumes or depends on that failure budget.

Replace caller-supplied submitter, machine and transport for plan,
preflight and submit. Local CLI, loopback and direct tailnet all share
the production principal `owner` for caps and keys. Record the kernel
host name, server name or verified peer DNS label respectively and the
transport as attribution. The injected in-process test API still models
multiple submitters.

A networked container can appear to be its worker's owner. Keep the token
off workers and out of all job data. The orchestrator stores 256 random
bits as 64 lowercase hex characters in `orchestrator/jobs.token`. Only
`jobs token` prints it as part of the registration line. `--rotate`
replaces the bearer atomically and retains the pin. Both readers
require a singly linked regular file owned by the effective user with mode
0600 and open without following symlinks. Require exactly 0700 on the
private state, orchestrator and TLS directories. Set 0600 on the open
staged token file before writing. Sync it before any TLS exchange. Sync
the parent after publishing TLS and before removing the previous pair.
If that sync fails, leave the exchanged directory intact under its
private staging name. Later commands ignore it.
After a successful sync, rename the staged bearer and sync the parent again. On failure
before bearer publication, unlink only that staging name. Report any
completed change and how to recover, including uncertain durability on
a directory sync error. A plain token retry syncs
the parent even if both files already exist.

The CLI checks job files and archives before upload. The server checks
decoded metadata, path parameters, output queries and each decoded 64 KiB
chunk. HTTP uploads use `JobsApi::put_screened`, whose default refuses
publication. Under the spool lock scan the complete file with 63 bytes of
overlap before publication. Remove a matching partial. Recheck even a
replayed final chunk for an existing digest. For every newly accepted
HTTP job, `JobsApi::submit_screened` holds the same lock through enqueue,
rehashes the archive and repeats the complete scan against this request's
credential. This covers local, older and pre-rotation publications without
a stored token fingerprint. Its default rejects archive submissions.
Returning an existing job by key never stages new input. These checks
catch an accidental literal bearer split at a chunk boundary.
They cannot stop deliberate encoding or a credential in an allowed mount.
Aggregate spool quotas and upload reservations remain open.

### Client and recovery

`tracti_client::jobs_config` resolves config and state paths, reads the
shared `JobClientSettings` table, opens the pinned remote and atomically
saves credentials on Unix. Linux hosts deserialize the same strict table
as part of their full settings validation. The desktop and remote CLI
read only the client table. Both trim the configured orchestrator URL
and treat a blank value as absent. An explicit CLI URL takes precedence.
`jobs_config::credential_saved(config, url)` validates the local file
without network access. Absence returns false. Malformed or unsafe
credentials return an error.

Saves lock the trusted parent directory and stage one private
`.tracti-jobs-credential-<random>.tmp` file there. The save removes its
own temporary file on error. A crash or a filesystem that refuses the
unlink can leave it behind. Never delete another file by pattern. If a
reader opens the old file just before replacement and sees zero links,
retry up to twice with the same checks on the newly opened file.
Set mode 0600 on the open file, write, sync, rename, then sync the
directory. An I/O failure before publication returns `Unavailable`.
A directory sync failure returns `Internal` and says the credential is
in place with uncertain durability.

Only a missing file at credential open gives `NotFound`.
Unsafe file metadata and malformed contents still fail separately.
Callers never need to stat the credential to decide what to display.
`tracti_model::jobs::text` holds the I/O-free streaming and single-line
escaping rules re-exported by the client and view.

`--remote` overrides `[client] orchestrator`. Without either the CLI opens
the local queue. `run --local` always stays local, as do worker, agent
and credential commands. Human output names the selected orchestrator.
`jobs remote add URL` reads one private registration line from stdin.
`jobs token` writes `tj1.<bearer>.<pin>` followed by LF. Both fields
are 64 lowercase hex digits. The desktop passes the same line to
`jobs_config::save_remote`. Save it atomically as `jobs-<sha256>.token`
beside `jobs.toml`. Hash the canonical endpoint including HTTPS scheme,
lowercase host, canonical bracketed IPv6 literals and explicit port
(default 443 for URLs). Reject trailing dots. Ignore the old shared
`jobs.token` there. Reject HTTP, missing pins and old bare credentials
before connecting or looking up a peer. Report the endpoint and the
registration command. There is no migration or cleartext fallback.

Resolve `localhost` to loopback directly. Otherwise accept literal loopback
or match an IP, full DNS name or unique short label in local Tailscale
status and verify the chosen IP with WhoIs. Pin that address for this
client. Only an exact `[client] allow_unverified` entry bypasses the
client's same-owner check and permits ordinary DNS (two seconds). Server
admission and TLS verification always apply. No queue fallback, proxy,
redirect or second resolution.

Require TLS 1.3 with rustls and AWS-LC. Compare SHA-256 of the full
leaf DER against the endpoint pin. Reissuing a certificate with the same
key changes its identity because the pin covers names, validity and
extensions too. Refuse intermediates. Use that one leaf as the only
WebPKI trust anchor, checking current validity, server use and the fixed
service name. Accept only ECDSA P-256/SHA-256 for TLS CertificateVerify,
then delegate verification to rustls with the leaf key. A certificate
alone cannot prove key possession.
Disable resumption, session storage, tickets and early data. Finish the
handshake within five seconds and the operation budget before writing
any HTTP bytes, including on retries, resumed chunks and log polling.

Write HTTP/1.1 directly to a fresh pinned connection per request, keeping
authorization outside wire-tracing serializers even at trace level.
Require HTTP/1.1 and CRLF framing. Only 200 supplies a successful JSON
result. Handle 4xx and 5xx as errors. Reject interim responses, upgrades,
redirects, other success codes, trailers and any transfer or content
coding. Require exactly one decimal Content-Length. Never reuse the
connection. Reject surplus bytes already buffered with the response.
Stop reading at the declared length without waiting for EOF. Later
surplus bytes go undetected and are discarded with the socket, so they
cannot become a second reply. Cap the status line and headers together
at 16 KiB and allow
at most 64 fields. Cap errors at 64 KiB, unit results at 64 bytes, log
and output chunks at 128 KiB,
node listings at 4 MiB, job detail at 8 MiB, job lists at 32 MiB and
other results at 2 MiB. Successful job-specific calls include
`x-tracti-job` and attempt-specific calls also include `x-tracti-attempt`,
including logs. Numeric job IDs beyond SQLite's signed 64-bit range
give 404. Require matching headers and verify identities carried
in JSON, including detail attempts, digests, event references, manifests
and named nodes. Log chunks add an optional length to the existing byte payload.

Use a two-second connect limit within one deadline per operation,
including any automatic replay.

| HTTP operation | Client seconds | Server seconds |
| --- | ---: | ---: |
| Queue operations including upload, submit, cancel, drain, resume, DELETE and ordinary resolution | 20 | 18 |
| Evidence check or forced resolution | 40 | 38 |
| Explicit node probes | 85 | 83 |
| Node enrollment, plan, logs, output chunks and manifests | 145 | 143 |

The server timer covers authentication through response construction
after route matching. A dispatch timeout returns 503 with an unknown
outcome. A blocking call may finish later and holds its permit until it
returns. Bound the queue connection mutex, SQLite busy timeout and spool
publication lock to one second each. The client reports a pending or
unknown outcome for socket, framing, identity or JSON failures after
possible delivery. Check show, list or nodes before another action.
Polling and file transfers use many such calls.

HTTP cancellation, ordinary resolution and removal commit intent and
wake the scheduler. Drain, resume and node removal complete in the queue.
No worker exchange runs under these HTTP permits. Stop and Fence still
allow up to 420 seconds on the scheduler, Collect up to 120. The local
CLI can perform a new Stop, Fence or Collect directly with no scheduler.
Pending requests need a scheduler for automatic retry.

On an unavailable or interrupted reply retry once with identical bytes
for submit, preflight, job detail and chunk or manifest transfers. The
same submit key reaches the queue, even if the first reply was lost after
commit. Advance offsets only on confirmation. The shared client validates
each output chunk against the requested limit and offset, including
progress and checked addition. The CLI also
checks manifest sizes and available hashes before publishing downloads. A fresh
invocation starts transfers at zero. Use an explicit key when retrying
a submission across invocations.

Escape controls and all Unicode format characters (category Cf) in
human-readable remote fields, errors and terminal logs. Terminal
logs and foreground streams preserve printable UTF-8 across chunk
boundaries, tabs and newlines, escaping other controls and invalid bytes.
`logs --raw` and redirected logs preserve bytes. JSON keeps base64 chunks.

## SSH worker transport

`jobs key` uses `ssh-keygen` (or `TRACTI_SSH_KEYGEN`) once for the
dedicated `orchestrator/jobs_ed25519` pair. Only the public line is
printed. `jobs worker authorize` validates one Ed25519 public key, discards
the comment and prints a `restrict,command=` entry for the worker's
absolute executable and `jobs agent --forced`. Optional `--config` and
`--state` paths must be absolute. Refuse controls, quotes and backslashes
that could interfere with the two levels of quoting. Installation and
host key verification belong to the owner. This restriction works with
OpenSSH. Tailscale SSH ignores `authorized_keys`. The tailnet's SSH rules
govern access, the login shell finds `tracti` on `PATH` and the agent
uses the default paths. A short name can resolve outside the tailnet.
Use the full tailnet name with a matching verified host key.
See [setup](../jobs.md#more-than-one-machine).

Forced mode re-execs the Linux binary with an empty environment before
logging and worker path discovery. Change to `/`, set umask `077` and
close descriptors above 2 even if the environment was already empty.
Ignore `SSH_ORIGINAL_COMMAND`, inherited
`HOME`, `PATH`, XDG and Tracti overrides. Use the effective uid and
`/usr/bin/getent` for the account home. Defaults are
`~/.config/tracti/jobs.toml` and `~/.local/share/tracti/worker`. Docker is
`/usr/bin/docker` with a fixed program search path. Synthetic integration tests
pin the CLI executable and require a test-only `fixture_docker` policy
and a worker-state fixture executable.
A normal build rejects the policy. A missing fixture stops the test agent.
The owner must restrict sshd environment handling, protect the login
shell and startup files, and secure the executable, all path components,
state and policy. Shell hooks and loaders can run before the agent.

Revalidate the enrolled `USER@HOST` (at most 320 bytes, restricted ASCII,
no leading dash) before spawning system `ssh` or `TRACTI_SSH`. No job field
enters argv. Ignore SSH configuration, require strict known host checks
and the dedicated private identity, disable the agent, forwarding and
PTY, use public-key batch mode, a five-second connect timeout and
keepalives. Both normal and probe SSH children run with `LC_ALL=C` and
`SHELL=/bin/sh`, without `ENV` or `BASH_ENV`. This also fixes the shell
for the probe's LocalCommand. Send protocol v1 on pipes. Reap failed
children and terminate their process groups. Only a proven failure before writing can be
`NotSent`. After one byte even a host key error, disconnect or invalid
reply leaves a launch uncertain. Hold its reservation until matching
inspection evidence or explicit resolution. A separate fresh probe
governs forced loss.

**Exactly-once launch and fencing assume honest workers.** SSH verifies
the speaker. A compromised worker with Docker access can return a false
retryable refusal, hide a running container and induce a duplicate launch
elsewhere. It can falsely acknowledge a stop or fence, leave work running
and cause capacity to be released early. No compromised-worker containment
is claimed.

`jobs nodes probe` sends Hello. `JobNode.probe` reports reachability,
protocol, enabled and enrollment state, Docker and NVIDIA runtime
registration. A new enrollment uses its handshake for diagnostics.
Unknown facts remain absent or unknown. A foreign Hello supplies only
the protocol number. Never use foreign inventory or launch evidence.
Docker status supplies `capabilities.nvidia_registered` to both Hello
and Inspect. A missing value stays unknown. Registration cannot qualify
GPU execution.

For explicit SSH enrollment and probe exchanges, drain stderr alongside
stdout. Retain up to 16 KiB in memory. Discard oversized diagnostics
and continue draining up to 32 reads per poll while checking stdout.
Map recognized OpenSSH exit 255 messages in the C locale to fixed
classes for DNS, routing, refusal, timeout, unknown or changed host key
and authentication. Distinguish an unusable agent or incompatible reply.
Return only a fixed explanation in the enrollment error or the optional
`probe.diagnostic`. Unknown failures can still report unreachable.
These messages cannot authorize forced loss.
A trusted worker can still exit 255 after authentication and mislead
the classifier, though no diagnostic advises accepting a key.

After Hello or a failed enrollment exchange, allow one second in total
for destination resolution and local Tailscale status. Classify the
addresses as a group. The lookup cannot identify which address SSH used.
Set `probe.tailscale_ssh` only if all resolved stream addresses match
one peer and that peer advertises `sshHostKeys`. A missing or ambiguous
lookup supplies no advice. This does not change authentication, issue
another worker request or affect placement. An identical add can return
the existing row without a handshake.

Passive `nodes` reads the last successful inventory for each current
enrollment. Committing a new enrollment wakes the scheduler. The first
successful background inspection also wakes it after sending the result,
so a reply outside the fleet grace period need not wait for a periodic tick.
Only the scheduler commits the sample after the usual enrollment and
removal checks. The scheduler records the queue receipt time in
`probe.observed_at` and `last_contact`. The CLI shows the age or flags
clock skew. Reachability describes that sample even after a later
failure. Live probes omit `observed_at`, replace the stored facts only
in the response and never update the cache. Enrollment alone can set
`last_contact` without supplying a stored inventory.

Each enrollment gets a durable generation. Capture it with the immutable
name, worker id and destination for every sample and exchange, including
staging, retained data and session retries. Validate these fields under an
immediate transaction for each nonblocking pipe write. Removal serializes
with that write even across processes. No new bytes can be handed to SSH
after revocation. Already buffered bytes cannot be recalled. Recheck
while waiting, before consuming results and at state transitions. A
replacement gets a new generation even at the same address. Idle sessions
poll for revocation every 100 ms. The serving handle prunes retired
generation links on node listing, removal and SSH link lookup. Carry
each maintenance task's captured binding through Stop, Fence and Collect
and verify it again in the result transaction.

**Only a failed route check backs off the route. A failed operation
delays only another try at that operation.** Keep the timers per handle
and enrollment generation. Double the delay from one second up to 30
seconds. The scheduler checks the route before first use and after an
exchange fails without a reply. A refusal or unexpected reply delays
only that operation and does not trigger a route check. Healthy
passes need no extra connection. To check the route, open one SSH
connection to the agent and close stdin without sending a request.
Allow five seconds for a successful exit. A failed check leaves
the route closed until a later check succeeds. While down, try just once
per retry window regardless of the number of pending jobs. This check
cannot authorize forced loss. Explicit Hello and loss probes remain fresh.

Key Stop, Fence, Collect, Launch and Wait separately by attempt. Give
Inspect its own timer. Track inventory pages by snapshot and offset,
manifests by attempt, and reads by attempt, file where applicable and
offset. Only the expected acknowledgement clears a timer. Stop and Fence
must match the attempt, and Fence must also match the digest. A missing
log, manifest or output is a final answer. A missing Collect record leaves
cleanup unconfirmed and increases the retry delay.
Presence checks and upload chunks for one archive share a timer
by digest. Only confirmation of the complete tree clears its failures.
A lost job reply alone says nothing about the route, even on SSH exit 255.

Once a production scheduler sees SSH, poll each enrollment independently
with one fleet-wide grace of at most 40 ms for new work. Keep one
inspection in flight with its original event sequence and worker attempt IDs.
After the initial inventory, a slow inspection can span passes while
stops, requested fences and collections proceed. On each SSH worker
start all pending stops and requested fences. Recovery of a forced-loss
fence also requires a completed inspection of the matching worker.
Allow only one stop or fence at a time per attempt. Separately, run up
to two collections and two snapshot transfers at a time. Each group
rotates from its own last start and skips work already running.
Rebuild the pending list from the queue on each pass.
After a forced fence, require a fresh inspection before placement.
After committing reservations, deliver in order per worker concurrently
across workers. Only join finished batches. Exclude unfinished batches
from unsent recovery and their workers from new inspections until delivery
finishes. During SSH delivery, continue stops, requested fences and
collections. Return no inventory sample for that worker, even after a
failed route check. A stop can fence its own launch before the worker
accepts it. The worker then refuses the late launch and the cancellation
stands. Background work retains the scheduler lock. Explicit plan and
probe requests also query workers concurrently. A plan contacts only
workers named in placement when that list is nonempty.

Only `PutArtifact`, `ReadOutput`, `Logs` and `InventoryPage` reuse SSH
sessions. Lend an idle session to one exchange at a time. Concurrent
transfers on the same enrollment use separate pipes so a stalled chunk
cannot block another transfer. Retire a session at 256 requests or
15 seconds idle. One deadline covers transmission, response and at most one replay of the same
frame on a new session. Require the exact request id, protocol and frame
size. A delayed reply for a previous request fails the next id check.
All other operations use one exchange per child, including Launch,
Stop, Fence and Collect. Locked agents can read ahead up to 8 MiB of
sequential logs for jobs without secrets. On exit, read again from the
requested offset because a live window can miss the last writes. Bypass
the cache for unconfirmed states and for logs that need secret screening.

### Qualification boundary

Hermetic tests use ephemeral loopback TLS, injected identities, an SSH
substitute, the real forced agent and fake Docker. Raw HTTP fixtures use
a rustls adapter for each end of the interrupted-reply tests. Cases
include certificate replacement, failed proof of key possession, silent
peers, capacity and shutdown, authorization, interrupted replies, chunk
replay, worker failures, stalled maintenance, enrollment replacement,
SSH deadline expiry, classified loss evidence and queue recovery. The
opt-in BusyBox path uses local Docker with the same loopback and SSH
substitute. Two real-machine runs used an orchestrator and client on one Linux
machine and a worker and second client on another, with the worker
reached through Tailscale SSH: the first on the previous transport, the
second on the independently reviewed TLS listener. The second covered
registration by tailnet name, address and short name with the real
owner check, refusals of TLS 1.2, plain HTTP and missing or wrong
bearers, an impostor on the jobs port with another certificate, bearer
and certificate rotation, restarts with jobs running, and a trace-level
search for the bearer and key. OpenSSH forced-command confinement, a
caller from another login or a shared or tagged device, a server
started before its tailnet address exists, an off-network worker, the
desktop app against a real listener and GPU execution remain untested
on real machines.

## Inputs and identity

`tracti_jobs::parse_yaml` deserializes one strict `JobSpec`. Unknown fields
fail even inside a source, resource request, placement or volume. Structural
errors report the field and location when available. `JobSpec::validate`
collects semantic errors in one `InvalidArgument` with field paths.
The CLI uses `decode_yaml` to apply overrides before validation and
defaulting. Local plan and submission reject GPU requests, oversized
Docker arguments and oversized submission frames. The CLI records the
owner principal, local transport, kernel host name, job directory name
or project override, `TRACTI_TAG`, optional Codex/Claude session id and `REX_BLOCK`.
An omitted idempotency key gets 128 random bits per invocation.

- Supply a name, image, nonempty command argv, positive integer CPU count
  and memory. Sizes are bytes on the wire. Integer binary units such as
  `512MiB` and `8Gi` are accepted on input. Shared memory defaults to
  `min(memory / 4, 2 GiB)` and must be positive and below memory.
- Source defaults to `worktree`. Only that mode accepts an explicit list of
  relative untracked paths. Both `worktree` and `head` require a snapshot
  description at submission, with a lowercase SHA-256, commit and dirty
  flag. `head` must be clean. Image-only jobs use `none` and omit the artifact.
  Submission records metadata. The Linux worker receives the archive separately.
- Empty placement allows any enrolled node. Network defaults to `on`,
  with `none` to disable it. Grace defaults to 30 seconds and accepts
  0 through 300 seconds inclusive.
  Named volumes default to read-only. Targets and the output directory
  (default `/outputs`) are absolute container paths and must be disjoint
  from one another, `/work` and `/run/secrets`.
- All ordinary fields, including argv and `env`, are public job metadata.
  `secrets` contains only variable names. A mapping, assignment or path is
  invalid. The worker supplies values locally. To guard against
  accidental disclosure, the environment type checks credential names
  case-insensitively and checks known credential value prefixes. It rejects
  `TOKEN`, names ending in `_TOKEN` and credential forms such as
  `*_API_KEY`, `*_ACCESS_KEY`, `*_SECRET_KEY`, `*_PRIVATE_KEY`, `*_SECRET`,
  `*_PASSWORD`, `*_CREDENTIALS` and `*_AUTH_CONFIG`. Public parameters
  including `PAD_TOKEN_ID`, `TOKEN_BUDGET`, `KEY_DIM` and `CACHE_KEY` are valid.
  Errors identify the variable and direct the caller to `secrets` without
  quoting its value. A name may not appear in both fields. These checks
  cannot detect arbitrary secrets. Never put credentials in public fields.

`SubmitJob` includes submitter, transport, machine, project, tags, session, Rex pane,
an idempotency key and the optional artifact. The in-process caller supplies
identity. HTTP binds it to the authenticated caller. Resolution inherits
the context project when absent, merges tags and fills shared memory.
For the v1 digest, sort and deduplicate tags, nodes and includes, sort
secret names and sort volumes by target. Keep argv order and use the sorted
environment map. Hash compact Serde JSON of `[spec, artifact]` in model field
order with SHA-256. Changing the source digest changes job identity.
Session and machine attribution stay with the first accepted submission.

`plan` inspects inventories and returns the resolved input, digest and
current resource candidates with a reason per excluded node. It makes no reservation and skips queue
ordering, caps and artifact staging. `submit` checks the caller's key
before its queue cap. An identical digest returns the existing job in its
current state. A different digest under the same key fails.

### Packaging and dispatch

The submitter finds the Git root from the job file, pins HEAD and lists
the index with NUL delimiters. Worktree mode adds explicit relative
file names and omits missing tracked files. The Linux reader opens the
job file without following links and uses `openat2` beneath a pinned
root for each source, rejecting links and special files. It reopens a
pinned regular file through its own descriptor. HEAD uses raw Git blobs
and modes via `ls-tree` and `cat-file --batch`, with replacements and
lazy fetching disabled. A missing commit or unsupported entry fails
strict HEAD. Worktree mode compares names, executable bits and file bytes
against the commit. Unborn branches record `unborn`. Outside Git require
explicit files relative to the job directory and record `no-git`. Both
cases are dirty. File reads are independent, so concurrent edits can
produce a mixed snapshot.

On Linux, packaging runs `/usr/bin/git` unless `TRACTI_GIT` specifies
another executable. Metadata queries have a 60-second deadline per call. Listings are bounded to 8 MiB and other metadata to
16 KiB. A failed discovery with an enclosing `.git` marker is an error.
The batch blob reader has a 120-second deadline, bounded headers and
exact lengths from the pinned listing. Kill timed-out Git children and
schedule reaping in the background.

Sort paths by UTF-8 bytes. Write only regular ustar entries with zero
uid, gid and mtime, modes 0644 or 0755, and two zero records. Check
archive size including padding and entry count before reading contents.
Reject `.git` components and enforce the worker's path rules. Limits
report the five largest files. Credential warnings print escaped paths.
See [Snapshot wire format](#snapshot-wire-format) for worker validation.

For a snapshot, `JobsApi::preflight` checks the resolved digest, key and
cap before upload. An identical retry skips upload. Submit rechecks
inside its write transaction and requires a published local archive for
a new snapshot job. `put_artifact` accepts up to 64 KiB of decoded bytes
per call. Compare any overlapping prefix before appending. Identical
chunks can replay without truncating another upload. A directory lock
serializes queue publication and eviction. Verify SHA-256, sync and
rename under `snapshots/`. The worker uses a separate lock per digest.

A tick probes `HasArtifact` and sends missing archives through bounded
`PutArtifact` calls. Start at most one transfer per eligible worker and
digest per tick. For SSH, keep the last result for each queued digest on
that enrollment while a background refresh runs. Wake the scheduler only
when the snapshot becomes ready. A failed refresh replaces the old result.
If Launch reports `ArtifactMissing`, clear readiness and discard any
overlapping refresh result. Return later launches in the batch for that
enrollment and digest to the queue as `not_sent`. They need staging and
consume no refusal allowance. Image-only jobs can use the current inventory. Include
workers where draining current reservations would let the job fit.
Select only workers that staged the snapshot. A failed or interrupted
transfer on one worker leaves other staged workers eligible.

Before staging, expire archives at the greater of retention and 60 seconds
unless a job still references them for dispatch or collection. Recheck
references under the SQLite writer lock. The worker checks age on Inspect under
`launch.lock` and tries the digest lock without waiting. New accepted
records include the mounted snapshot digest or an empty image-only
marker. Preserve trees for all accepted records. A legacy accepted record
without mount information or an unfinished Collecting record pins all
trees. Presence checks and chunk replays refresh the worker tree age.
Published trees get the same minimum 60 seconds as archives, partial
uploads and abandoned extractions. Sweep the latter two even when all
trees are pinned. This grace protects publication through submission
and staging through launch. No aggregate storage cap is enforced.

## Durable state and transitions

`Orchestrator::open` uses `jobs.db` in the supplied directory. The queue
has its own migrations, SQLite `user_version`, foreign keys, WAL and
`synchronous=FULL`. The initial schema is frozen. Append subsequent
migrations to `MIGRATIONS` in `store.rs`. The SQLite `application_id`
is `TJOB` in big-endian byte order. Reject unmarked draft databases
before opening them for writes, including drafts with version 1.
Writes use immediate transactions. Read-only operations use
deferred transactions on the same connection. The queue never syncs.

The queue row binds the controller and stores project cursors and a request
generation. `jobs` enforces uniqueness of (submitter, key). Under the
production owner policy, count old jobs toward the same caps and look
up keys across historical identities, including tombstones. Refuse
ambiguous historical matches. `attempts` is
keyed by (job, number), starting at 1. Each attempt keeps the worker id,
original node name, immutable reservation and any refusal reason. Only the
latest attempt of an active job holds capacity. `events` orders observations
by sequence. `nodes` persists a unique worker id, destination, command,
drain state and contact metadata. Migration 2 adds nullable
`nodes.inventory` for the serialized inventory facts in `NodeProbe`.
It preserves existing capacity and leaves inventory null until the
scheduler receives a successful sample. Never store SSH diagnostics
or advisories here. An older binary rejects the newer queue schema.
Times are UTC milliseconds. Source bytes, log chunks, output files and
resolved secret values have no storage column.

The job and attempt transition functions reject every edge outside this
table, including self transitions. A repeated observation needs no transition.

| From | Allowed destinations |
| --- | --- |
| Queued (job only) | Dispatching, cancelled |
| Dispatching | Running, uncertain, cancel requested, succeeded, failed, not sent (attempt only), queued (job only after non-delivery or a fenced capacity or missing-artifact refusal) |
| Running | Uncertain, cancel requested, succeeded, failed |
| Uncertain | Running, cancel requested, succeeded, failed, manually lost, forced lost |
| Cancel requested | Cancelled, not sent (attempt only with proof of non-delivery), uncertain (attempt only after an unconfirmed stop), manually lost or forced lost (job only with an uncertain attempt) |
| Not sent, cancelled, succeeded, failed, manually lost, forced lost | None |

Starting a host or ticking a standalone handle takes an exclusive OS file lock on
`jobs.db.scheduler` beside the canonical database path. The handle owns
scheduling through the last background exchange. Dropping the final
owner explicitly unlocks the file, including after a poisoned tick. A child holding a duplicate of the
open file description cannot delay the next owner's first tick. Another
handle can still use the API, but its tick returns `Unavailable` while the
owner holds the lock. Overlapping ticks on the same handle also return
`Unavailable`. If an interrupted tick poisons the guard, close and reopen
the handle. Only scheduler handles take these locks. API calls can proceed during worker exchanges.
No database lock spans a wait for an agent. One nonblocking pipe write
at a time is serialized with enrollment changes.

Each tick recovers unsent reservations outside active delivery batches.
Retry stops, run due collections, inspect workers including exited
containers and recover forced fences. In a distributed queue the worker
task checks which snapshots to stage with its inspection. Otherwise stage after
reconciliation. At the start of each inspection, record the worker's
attempt IDs and the page limit they allow. Removal deletes the attempts.
If a sample still lists one of those attempts after its job was removed,
discard only that worker's sample and retry on the next wake or tick.
Otherwise the container would look like an orphan and could make healthy
jobs on the worker uncertain. Unrelated removals leave the sample usable.
A container already unknown at the start still conflicts.
Reconcile outstanding attempts and re-read the queue, enrollment
generations, drain status and reservations before choosing placements in
stable order. A snapshot job earns bypass protection only on nodes
where staging succeeded and draining reservations would let it run.
Validate each complete launch envelope and commit reservations **before
sending any launch**.

Each prepared launch has a durable `unsent` row in that transaction.
Consume the row when rechecking the dispatch immediately before delivery.
Skip delivery for attempts already finished or removed by another caller. On shutdown or error, release the untouched
reservations as `not_sent`. If cleanup cannot commit, the next tick
recovers those rows before reconciliation. If saving a proven pre-write
failure fails, restore its row in a separate transaction before retrying
cleanup. A crash after consuming a row can leave a dispatch without proof
either way. Treat that as uncertain.
The reply transaction discards a Launch reply from a retired enrollment
before recording any evidence. A launch reply can change job state only
while its dispatch is current.

- A lost or ambiguous launch reply blocks all remaining sends to that
  worker for the rest of the tick. This holds even if cancellation has
  already changed the job state and Stop is still in flight. The
  cancellation keeps control of the job. Other workers can proceed.
  A dispatch known never to have been delivered ends as `not_sent`,
  including local frame rejection. The job returns to the queue with a
  reason and its next attempt gets a new number. Non-delivery consumes
  no worker refusal allowance.
- Identity includes worker id, attempt, deterministic name
  `tracti-<job>-a<attempt>`, digest and reservation. Conflicting or orphan
  inventory blocks the node. Adopt a matching running or exited container.
  A zero exit without positive OOM evidence succeeds. Other exits fail.
  Docker OOM detection is best effort. Use a positive `State.OOMKilled`
  flag. For exit 137 without that flag, query bounded OOM event history
  for the verified full container id and recheck the flag if needed.
  Optional lookups share three seconds per inventory, starting with the
  first lookup. After that, keep the exits and report unknown OOM cause
  unless positive evidence is already available. Events can age out and a signal alone is ambiguous. The legacy `oom`
  bool remains a positive indicator. Additive `oom_evidence` reports
  `inspect` or `event`, defaulting to `unknown` for absent evidence.
  A later positive finding for the same exit code and original worker
  finish time upgrades the cause without changing the outcome, timing
  or charges. An identical timing sample needs no new event.
- A worker refusal under the launch lock fences that attempt against later
  delivery. A capacity refusal (pressure, CPU or memory pool, free memory,
  GPU busy or GPU evidence) or a missing artifact before create fails
  the attempt and returns the job to the queue with that reason. The
  scheduler stages again and uses the next attempt number.
  `max_launch_refusals` bounds these requeues per job. Zero fails the job
  on the first refusal, and a bound of N fails it on refusal N+1. Disabled
  and policy refusals fail the job immediately. There is no user-facing
  `retries` option.
- A lost launch reply, ambiguous worker error, missing container or creation
  without a confirmed start leaves the attempt uncertain. Keep the
  reservation. Never create a replacement or repeat the launch on a guess.
  Both `plan` and `tick` exclude a node for an uncertain attempt, including
  during cancellation, unless the current inventory verifies a matching
  container with `unconfirmed_status` and an active reservation. A missing
  container, a merely created container or a pending fence still blocks
  placement. The cached node summary lacks the live container identities.
  It reports an inventory conflict for uncertain attempts even when a fresh
  plan can use the remaining capacity. A tick
  can reconcile uncertainty from a matching start or exit when there is
  no pending cancellation or resolution. A confirmed exit without any
  reported start records only the end and contributes no compute.
- Queued cancellation completes locally. For a reserved dispatch, cancel
  and delivery compete for the exact attempt's unsent row under the writer
  lock. If cancellation consumes it, mark the attempt not sent and the job
  cancelled together. Recovery does the same for a pending cancellation
  with restored proof of non-delivery. If the transport proves non-delivery
  after cancellation has committed, finish that exact attempt as not sent
  and the job as cancelled in the reply transaction. Otherwise commit cancel intent
  first. HTTP returns `cancel_requested` and leaves Stop to the scheduler.
  Repeated cancellation in this state changes nothing and sends no Stop.
  A matching stop acknowledgement saves the confirmed start and exit
  if still missing, completes cancellation and releases capacity.
  Launch and Inspect can supply either time during cancellation. A delayed launch cannot undo the worker's stop fence.
  An unconfirmed stop leaves the job cancel requested
  and its attempt uncertain. A missing container stays unresolved until the worker confirms absence and fences it. Active reservations prevent removal.
  After forced loss, an SSH route can be retired with its fence pending.
  Local and injected routes require the fence acknowledgement first.
- Planning and scheduling read the latest event sequence immediately
  before inspecting **each node**. A matching running observation can be
  stale if a stop or fence acknowledgement for that attempt committed
  after the node's boundary. Ignore it for this inspection. A later snapshot
  showing a cancelled or manually lost job still running is a conflict.
  If the job is still running after a forced loss, the scheduler reopens
  the fence and blocks placement on that worker while continuing to
  reconcile other jobs. Duplicates and mismatched identities always conflict.

### Owner resolution

Both operations below require the exact current uncertain attempt, even
when its job is cancel requested. Check it before the worker exchange and
again inside the terminal transaction. That transaction releases the
reservation and records the decision on the job, attempt and event
history. Neither
operation retries the job. The in-process caller is trusted. HTTP
requires fresh owner authentication and the token for both operations.

- `resolve_lost` saves the exact attempt as `JobDetail.resolution_requested`
  on the HTTP path. The scheduler asks the worker to stop the matching
  container and fence later launches. A matching `Fenced` reply confirming
  absence or a stopped container is required to commit `manually_lost`.
  Lost, invalid and refused replies leave the reservation in place.
- For interactive forced loss, `loss_evidence` previews the classification.
  The CLI names the evidence and warns that execution may continue.
  `confirm_loss` probes again and requires the same classification.
  With `--yes`, `force_resolve_lost` performs just the committing probe.
  Store the result as `JobEvent.loss_evidence` with the terminal event.
  Each SSH probe is fresh even in backoff. Other transports require an
  explicit `Unreachable` result.

For SSH allow 25 seconds overall. Check private key ownership and mode,
then require `ssh-keygen -y` to read the Ed25519 key without a passphrase
(three seconds). Resolve names with `/usr/bin/getent ahosts` (three
seconds). A missing name qualifies. For literal IPs skip name resolution.
Deduplicate stream addresses in resolver order. Split the remaining
five-second TCP budget equally among the addresses still to try on port 22.
Recalculate before every dial. If the next share is below 500 ms,
stop without dialing or returning evidence, even if earlier addresses
failed. Any connection rules out TCP loss evidence.
Only classified failures across all addresses qualify as refusal,
unreachability or timeout. After a successful connection use a new
OpenSSH child with `LC_ALL=C` and up to 15 seconds for Hello. Accept only
these two outcomes.

- Exit 255 with empty stdout and at most 16 KiB of stderr. Require the
  exact `REMOTE HOST IDENTIFICATION HAS CHANGED!` warning banner, then
  the final two lines `Host key for HOST has changed and you have requested strict checking.`
  and `Host key verification failed.`. Require the full destination host
  after `@`, ignoring ASCII case. At port 22 even IP literals are bare.
  Reject truncated names and `[host]:port` forms. The missing-entry diagnostic
  (`No … host key is known`) does not qualify. Wording comes from the
  installed OpenSSH_10.2p1 Ubuntu-2ubuntu3.8 client in the C locale.
  Confirm these diagnostics and LocalCommand ordering with a real sshd
  during qualification.
- A live process at deadline after delivery of Hello, with exactly the
  fixed authentication marker printed by the probe's OpenSSH local
  command and no worker bytes.

A timeout proves only that no answer arrived. Authentication failure,
an unusable local key, malformed replies, unknown exits, shutdown and
enrollment changes cannot authorize forced loss. Keep a durable
`fence_pending` flag on forced loss. The worker id carries this block
across restarts and routing changes. A different worker at the recorded
destination cannot clear the fence or take the reserved worker's place.

When the worker returns, a tick sends Fence even if inventory is empty,
since delivery may be delayed. A matching acknowledgement clears the
pending flag and the scheduler inspects the node again before placement.
Capture pending fences with the worker's attempt IDs before Inspect.
An inspection begun with a pending fence can reconcile other jobs, but
cannot authorize placement or contradict a later acknowledgement of that
fence, even if the reply arrives after confirmation.
A lost acknowledgement leaves the flag set for the next tick. If the
worker later reports a matching live container for a forced loss, restore
the flag and repeat the fence and stop through the current verified route
for that worker id. Planning never sends a fence.

## Compute accounting

`GET /v1/jobs/stats` accepts optional UTC instants `since` and `until`.
The CLI parses `--since` like usage, defaulting to seven days. The end
defaults to the queue clock and is capped there. Reject a start after
that effective end. Times are milliseconds.
Durations intersect the half-open range. Counts use the latest outcome of
each job or attempt active in the interval, including instantaneous events
starting in it and events in the current millisecond for a live read.
An item can appear in both adjacent windows. Only its time splits.

`job_accounting` contains an immutable projection of each queue event,
keyed by event sequence. The same transaction saves the attempt, appends
the event and fires the insert trigger. The accounting view preserves project,
priority class, original node, numeric job and attempt IDs, reservation quantities, timestamps and
outcomes. It omits job names, commands, environment, logs, device IDs,
submission keys and worker credentials. Output collection and removal
leave this history intact.

The scheduler records matching Inspect evidence on receipt, before a
second inspection, another node or a fence can supersede it. Planning
remains read-only. Validate enrollment, worker, unique attempt, container
name, reservation, digest and confirmation status. A pending cancel,
resolution, removal or terminal outcome still permits recording evidence
for the retained attempt. This never releases a reservation or transfers
control of the state transition. Concurrent exchanges on one handle
serialize evidence storage after sampling receipt.

`worker_times` retains raw readings, worker sample and queue receipt by
event sequence. Keep the first reading that supplies each endpoint,
plus at most four additional changed readings per attempt. Count across
all reply types using durable rows, including through restarts and job
removal. An exhausted evidence allowance never prevents a first endpoint
or a state transition. Skip unchanged readings. A timing-only event uses
the internal reason `"timing"` and fires the accounting trigger without
changing job state. Exclude it from
public transition history, stop acknowledgements and expiry decisions.
It updates only the runtime endpoints in stats. The transition history
determines which windows count the attempt and job.
Evidence survives removal. A confirmed interval contributes its duration
even if the state transition is still pending.

Launch, Inspect, Wait, Stop and Fence replies carry an optional
`AgentResponse.worker_now` sampled after the operation. Capture receipt
as the transport returns, before any lock or database wait. For each
endpoint use the first accepted reply reporting it. Across queue handles,
the first identity-checked reply to commit fixes the endpoint and both
conversions of the same worker reading fall within the error bound below.
Add that reply's `receipt − worker_now` to the reading, or use it raw when an
older v1 worker omits the sample. Clamp start between dispatch and
receipt, and exit between start (dispatch if absent) and receipt.
If the queue clock moves backwards past the lower bound, use that
bound. A start first reported after an exit cannot exceed that exit.

With stable clocks a sampled reading can be off by the delay of the
reply carrying it, plus millisecond rounding. Clamping a delayed start
can also move an earlier exit forward to that start. If the worker
clock steps between an event and its reply, or a sample is missing,
error can span the clamp window. Each endpoint is written once.
Subsequent events copy the stored interval. Stats intersect this same
interval shown by `get` and `list` with the query range, without
recomputing offsets or substituting later event times.

Fold the history in job and sequence order. A later observation replaces
the previous one for that attempt. Count a job once per project and once
per participating node, even across retries. Sum each spell in `queued`
up to dispatch, cancellation or now. Credit that wait to the project and,
when dispatched, to the chosen node. A pending-reason change does not
restart a wait. A queue-only interval contributes no attempt count.

Charge reservation times elapsed time from confirmed start to confirmed
exit. A running attempt, including one still running under a cancellation
request, counts through the query end. Missing start, missing terminal
exit, non-delivery, refusal and uncertainty yield no inferred runtime.
A fence can establish both endpoints for a manually or forcibly lost
attempt. Charge the confirmed interval once and keep the lost outcome.
The later exit belongs to the attempt and leaves the job's first
terminal time unchanged.

Compute sums use checked integer arithmetic. JSON gives `core_ms`,
`memory_byte_ms` and `gpu_ms` as decimal strings for exact wide integers.
`queue_wait_ms` remains a JSON number. Convert floating-point hour
totals once per group after aggregation.

**Known limit.** Even a short stats range folds the entire accounting
history under the queue connection lock. Large histories can delay
other reads and writes on that connection.

## Output access and retention

`JobsApi::logs`, `output_manifest` and `read_output` route by the attempt's
durable worker identity even if its current enrollment name has changed.
Validate the echoed attempt, manifest bounds and digest syntax, and check
each chunk's length, progress and next offset. The CLI
refuses truncated manifests and sums sizes in u128 before any writes.
The default maximum is 10 GiB, adjustable with `--max-size`. The target
tree must be private to the writer and remain in place. Fetch walks pinned directories, rejects
symlinks and mount crossings beneath the target, writes a new private
file in its destination directory and verifies its size and optional
digest. Publish with no-replace rename unless forced. Atomicity is per
file. Even forced replacement never truncates an existing inode.

In the current state machine, every earlier attempt was unsent or
refused before create. Only the last attempt can own a container. The
worker requires a retained container to read outputs and Collect removes
shared outputs on the last attempt. Retain both together until the
configured age since the last terminal event (default seven days).
Collection requires a durable terminal decision and no pending fence.
Remote `JobsApi::remove` commits `JobDetail.removal_requested` when
worker cleanup remains. The scheduler removes the row automatically
after confirmation. A job needing no worker cleanup can disappear in
the initial transaction. Local removal attempts collection directly. A matching
`OutputCleanupFailed` records the optional errno in `JobDetail.collection`.
Retry on later ticks even after early removal failed. A failed removal
keeps the job visible. Repeat a failed local removal after cleanup
succeeds. Other ambiguous
replies leave collection outstanding. Only `Collected` confirms worker
cleanup for a sent, accepted attempt. Replay of a completed Collect with
matching digest returns `Collected`. On Collect, `NotFound` means the
worker has no record or the container is absent without proof of exit
or fencing. It cannot authorize removal. A matching durable fence or a
journaled exit permits cleanup even if the container vanished. Keep
the protocol at version 1.

Removal drops attempt data, clears resolved input and context and hides
the row. Keep the id and submitter/key tombstone to prevent resurrection
or reuse of a fenced worker name. Keep event sequence numbers stable for
inspections already in flight.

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
An unresolved accepted attempt still holds its reservation after its
container disappears. Both workers retain that job's outputs when an
earlier attempt is collected. Once the Docker worker confirms an exit,
the reservation stays released during collection, even if the row changes
to `removing` or `dead` or disappears.
A live or unreadable row still holds the full reservation. Without a
confirmed exit, keep the full reservation until the worker records removal
or absence, even across a crash or a lost removal reply. Collect writes
that record after trying output cleanup, whether cleanup succeeds or fails.
In the 16 GiB regression, 5 GiB outside use and 1 GiB resident leave
10 GiB free. A new 6 GiB request, 2 GiB reserve and 7 GiB remaining
growth require 15 GiB. Admission fails even if the managed limits fit.
CPU burst only relaxes the future CPU ceiling. It still reserves the
requested CPUs. GPUs default to zero. Each selected UUID must have unique
evidence of a usable NVIDIA runtime, no outside CUDA process, total and
free VRAM readings and no existing reservation. Free VRAM cannot exceed
total VRAM and must meet the requested minimum at placement and launch.

Before ranking transient reasons, exclude nodes whose CPU or memory
pool is too small, that have too few authorized devices, or that have too
few devices with enough total VRAM. Missing telemetry does not prove
permanent infeasibility. A request that no node can satisfy reports
`no_eligible_node` and receives no bypass protection.

Order classes high, normal (default), low, idle. Rotate lexicographically
among projects after the last dispatch in each class, oldest job id first
within each project. A skipped job that could fit after existing reservations
drain counts later placements on those nodes as bypasses. At the positive
`bypass_limit` it keeps its turn in its class and prevents further bypass
there. The drain estimate adds back managed resident memory up to the
reservation. For a GPU with a managed holder, the estimate can use total
VRAM as the ceiling after the holder exits only if both readings are known
and free VRAM is at most total VRAM. Contradictory readings remain invalid
and cannot grant bypass protection.

Caps apply per submitter across projects. A dispatch keeps its queue slot
until its outcome commits because it may return to the queue. Dispatching,
running, uncertain and cancelling attempts count toward the running cap.
Every queued job has a pending reason, initially `awaiting_tick`. A missing
sample (including a node added after inspection) ranks below any concrete
reason. If it is the only explanation, keep the previous reason without
recording a new decision. Placement still requires fresh evidence.
When several nodes fail,
a capacity constraint on an eligible node takes precedence over policy,
draining, unreachability or no eligible node. Ties keep the first reason
in node name order.

## Worker protocol

`JOBS_AGENT_PROTOCOL` is 1, independent of usage sync. Every request carries
the protocol, request id and controller id. Replies echo protocol and
request id. A serialized JSON frame is at most 1 MiB. Controller ids are
nonblank and at most 1024 UTF-8 bytes. Compact JSON for the resolved
`[spec, artifact]` digest input is at most 512 KiB. Node names, worker ids
and GPU device ids are nonempty and at most 128 UTF-8 bytes each. Optional
GPU names also have a 128-byte limit. The worker may advertise at most
512 GPU ids and 512 device readings. These bounds leave room for JSON
escaping even if every device is reserved.
Check node names during enrollment and placement validation. Reject
oversized identifiers and device lists in Hello or inventory as protocol
errors before the worker can influence placement, provisional reservations
or bypass counts. The controller still checks the complete launch frame
before dispatch. Malformed and oversized frames are protocol errors.
Reject an incomplete inventory as a whole. The worker bounds manifests
before encoding the response. Check frame size before decoding. Log, artifact
and output byte fields use standard padded base64 strings. The 64 KiB chunk limit and 50 MiB
artifact limit apply to decoded bytes. Offsets, file sizes and digests
also refer to the original bytes.

- Hello reports capabilities, including the worker's stable random
  `worker_id` and whether it is enabled. The fake generates its id once
  and keeps it for its lifetime. The Linux worker persists it. Initial
  Hello discovers the id. Subsequent requests specify the expected worker
  id and a different recipient rejects them before acting. Inventory
  must agree with the enrolled id. Enrollment binds one controller.
  A disabled worker refuses enrollment and new launches. Its enrolled
  controller can still inspect, wait, stop, read logs and outputs,
  transfer artifacts and collect.
- `JobsApi::add_node` accepts a `JobNodeInput` with `name`, SSH destination
  `ssh` and optional `command`. An identical mapping returns locally even
  if the worker is disabled or offline. A different mapping under the same
  name is rejected. A new enrollment checks Hello, rejects duplicate worker
  identities under different names and rechecks the mapping at commit.
  The local host uses the process transport described above.
  Removing a routing entry never transfers ownership.
- Launch verifies the spec digest, policy, artifact presence and reservation.
  Admission, create and start serialize with stop and fence intent. Launch
  returns evidence and the container observation. A replay cannot restart
  an exited or collected attempt. Outputs belong to the job and persist
  across attempts. A new attempt requires the same spec digest as earlier
  runs and cannot overlap a live or unresolved attempt of the same job.
- Inspect returns all owned containers. For an accepted attempt missing
  from the listing, include its journaled confirmed exit with the original
  attempt ID, digest, reservation and recorded start if available. A current
  row always takes precedence, even when unreadable. Never replay a timestamp
  from a dead or removing container as proof of exit. Collection ends replay.
  If compact Inventory JSON exceeds
  1 MiB minus 256 bytes, the worker freezes those bytes and sends the
  first page. Each `InventoryPage` returns 767 KiB before base64 encoding,
  except for a shorter last page. Every page fits one 1 MiB frame. The
  agent checks enrollment on each request. The Docker worker keeps the
  four most recent distinct large snapshots as disposable files under
  `inventory/` in its private state. The fake keeps four in memory.
  The controller requires consecutive offsets, a constant length, the
  same snapshot SHA-256 on each page and a matching hash on reassembly.
  Limit the whole transfer to 2 MiB plus 1 KiB and the serialized
  reservation size per attempt recorded on this worker. Each retained
  exit fits its own allowance. There is no fixed exit count limit.
  Memory and transfer time still grow with the inventory.
  Missing pages, eviction or changed identity fail the entire sample.
  Use the original event boundary and the final page's clock and receipt.
  Check identities and missing containers as for a single frame.
- Wait accepts at most 5 seconds.
  Stop and Fence accept at most 300 seconds of grace. Both serialize with
  launch and prevent late starts. Both can confirm absence without inferring an exit or a runtime. `Fenced` echoes attempt id and digest, with
  an exit status for a stopped container. Both `Stopped` and `Fenced`
  include a confirmed `started_at` when available, `execution` (never_started,
  started or unknown) and independent `oom_evidence` for partial history.
  In the owner's `show --json` attempt list, either endpoint proves execution.
  A refusal or proven non-delivery establishes non-execution. The queue
  labels other attempts without endpoints `unknown` even when the worker
  could rule out a start locally. Plain `show` prints `Execution unknown`
  only for cancelled or lost attempts with that result.
  Keep a previously confirmed start if the reply lacks one. The fake
  keeps fence records in memory across orchestrator reopens. The Linux
  worker journals them across processes.
- Logs use a flat query, e.g. `GET /v1/jobs/7/logs?attempt=2&offset=0&limit=4096`.
  The worker receives the full attempt id. Log and output reads take a byte
  offset and a limit from 1 through 65536. Replies return bytes, the next
  offset and an end-of-file flag. At or beyond the end of a log, return an
  empty chunk with the requested offset unchanged and `eof` set.
  `LogChunk.total` describes one worker read, which a session can cache
  across chunks. Omit it for jobs with secrets because screening covers
  only the requested band and its overlap. Older workers may omit it too.
  The orchestrator and client reject a nonempty chunk ending past its
  total. An empty EOF past the total is valid after rotation. The same
  offset can refer to different bytes even if the length stays the same.
  On a shorter total the CLI follower warns on stderr, drops any partial
  character and reads again from zero. Without a total it keeps the offset.
  `LogQuery::length(attempt)` uses an empty EOF read at `u64::MAX`
  with limit 1. No log bytes can be returned at that offset. For a tail,
  subtract N from the optional total with saturation at zero and read
  from there in bounded chunks. Rotation or new writes can change the length. Docker counts the
  stream it already drains without buffering the skipped bytes.
- Artifact presence and sequential upload chunks use SHA-256, verified at
  the final chunk. Tests can stage artifacts directly at the fake.
- `OutputManifest` lists the job's files by relative path and size. The
  SHA-256 field is optional. Both workers visit at most 4096 entries per
  call, counting directories encountered during traversal, and leave room
  in the 1 MiB frame for the response envelope. `truncated` signals that
  either limit cut the listing short. Only files up to 8 MiB receive a
  digest, with at most 32 MiB hashed per call. Omitting a digest alone
  does not set `truncated`. `ReadOutput` reads one bounded chunk. Supply
  a retained attempt id for either operation and a relative path for reads.
  Both use `OutputPath`, which rejects absolute paths, empty or
  dot components (`.` or `..`), backslashes and NUL at construction and
  decoding.
  SSH reuses the connection for successive chunks.
- Collect acknowledges a retained exited container after the caller has
  durably recorded its outcome. Matching completed collection replays
  return `collected`. Wait and Logs on missing or already collected
  attempts return `not_found` without changing state.
  Missing outputs also return `not_found`. See [retention](#output-access-and-retention).

The synthetic tests in `crates/tracti-jobs/tests` exercise these contracts,
including separate SQLite connections, crash boundaries, cancellation
during launch, missing evidence and delayed delivery.

## Linux Docker worker

### Entry points and settings

Job commands bypass the usage engine entirely. The following environment
settings apply to the ordinary local agent. Forced mode uses the fixed
[SSH worker rules](#ssh-worker-transport).
Each request rereads `jobs.toml`. Hello uses a read-only journal snapshot
and the other commands take the worker lock. `TRACTI_JOBS_CONFIG`
overrides its path. Otherwise use the directory of `TRACTI_CONFIG`, falling
back to `$XDG_CONFIG_HOME/tracti` or `~/.config/tracti`. No worker settings
go in the usage config. Unknown fields fail at every level. An absent file
or section gives the disabled default.

Example for a machine with the listed image already installed, with all
policy sizes in bytes.

```toml
[worker]
enabled = true
pool = { cpus = 4, memory = 8589934592 }
reserve = 2147483648
allowed_images = ["busybox"]

[worker.volumes.data]
path = "/srv/datasets"
read_only = true
```

The local status JSON flattens the effective capabilities and adds
`controller_id`, `cpu_count`, `nvidia_runtime_registered`, `nvidia_runtime`
and admission evidence. A volume maps to its read-only bit. No status or
Hello field contains a volume's host path.

The agent consumes newline-delimited v1 JSON until EOF and flushes one
compact response per line. It drains oversized lines without buffering the
rest or acting on a prefix. A frame that cannot be decoded receives
`invalid` with request id 0. A failed worker exchange receives
`refused: unreachable` with the original id. This leaves a potentially
delivered launch uncertain. Only fixed diagnostics reach the log filter
on stderr. Worker and controller checks precede Docker access. Controller
identity fences an already trusted connection. It provides no transport
authentication. For OpenSSH, restrict the dedicated key to the forced
agent. For Tailscale SSH, enforce access through the tailnet SSH rules.

### State and recovery

`TRACTI_JOBS_STATE` overrides the default `worker/` beside the default
usage database path (including a `TRACTI_DB` override). Usually this is
`~/.local/share/tracti/worker`. The directory must be private to its owner
(exactly 0700, including on a worker with no scheduler). Set the mode on
each new directory even under a restrictive umask. Create the journal
staging file and launch lock with mode 0600. Keep the directory and its
parents under local administrative control. Do not replace it to switch controllers. Losing the directory
also loses the worker identity and fences.

The first integrated version freezes the worker journal format, the
initial jobs database migration and the agent protocol number. The
journal requires `version: 1`. A missing or unknown version makes the
worker unavailable. Status fails and agent exchanges return
`unreachable` without rewriting the file. There is no upgrade path for
pre-integration test journals. Use matching builds for protocol 1.

- `launch.lock` protects policy and journal transitions, admission and
  create/start across processes. Hello reads the atomically published
  journal without waiting behind create or start. A missing journal still
  needs locked initialization. Recheck worker and controller identity
  after probing status so a concurrent enrollment cannot expose foreign
  capabilities. The CLI receives no lock descriptor.
  Inventory and host probes run outside it. The worker rereads the journal
  and policy under lock and verifies the state directory, worker and controller.
  Launch and Inspect repeat the sample if any journal entry or the worker
  policy changed. They retry for 30 seconds from the start of sampling.
  If the first sample alone takes that long, allow one more sample
  while the exchange still has time. Count from request handling,
  including the first lock wait, against the 120 seconds for Inspect
  or 180 seconds for Launch. The transport enforces its own deadline.
  If the last successful sample is already stale, Inspect is unavailable.
  For Launch, check the latest journal under the lock. An existing entry
  gives an inventory conflict. Otherwise write and sync a fence before
  refusing with `pressured`. This reports contention during admission and
  counts toward `max_launch_refusals`. Every create requires a recorded
  acceptance under this same lock, and no attempt entry is ever deleted.
  A failed probe or journal write cannot give this retryable refusal.
  Stop, Fence, Collect, Wait, logs and outputs check only the requested job
  across all its attempts. Changes to its records, run evidence, container
  IDs, late creates or writer protections require a new sample. These calls
  become unavailable after four unstable samples. Wait releases the lock
  before sleeping.
  Log and output reads, hashing, artifact uploads and output cleanup run
  outside this lock. Discard a read if the job's attempt records, container
  IDs or writer protections changed during the read.
  A per-job file lock serializes stop, fence and collection for that job.
  After collection, unlink it while holding both locks if only fences
  and retirement markers remain. A late Stop or Fence does the same on
  an already collected attempt. Waiters check the inode link count
  under both locks and reopen a retired lock before doing any work.
- `journal.json` stores a 128-bit random worker id, enrolled controller
  and an entry per deterministic attempt name. Each change writes a
  temporary file, syncs it, renames it and syncs the directory. Failure
  to decode an existing journal stops the exchange. Entries are retained
  indefinitely. This file is independent of the orchestrator's SQLite
  database and of usage sync.
- A new launch records a fence before it can return a refusal. The worker
  validates the digest, artifact, exact reservation, current policy,
  inventory and host evidence. It records acceptance with the digest and
  reservation before create. Record the verified full container ID in
  `container_ids` before start or on later discovery after a lost reply.
  Only the original launch invocation may start the container.
  Each Docker verification call has a 10-second deadline. Create and
  start each have 30 seconds. Expiry leaves acceptance durable and
  the result uncertain. Inspect reconciles the actual Docker state.
  A timed-out CLI cannot keep the launch lock. Host I/O errors during
  preparation also leave the exchange uncertain. A missing accepted
  attempt holds its full reservation until resolved, unless a confirmed
  exit was already journaled. The worker records natural exits on
  observation, including immediately after start. Keep the confirmed status
  and attempt ID separately from partial history so a lost Inspect reply
  can be recovered after pruning.
  A Docker `created` observation has neither start nor exit. A replay may
  observe the same container, including a fast exit. It cannot start it.
  If Fence confirms absence after acceptance with no known container ID,
  remember that a create can still arrive. Keep that fact through collection.
  On discovery, verify the name, labels and never-started state, then
  remove that container by full ID and leave the fence in place.
- Stop and Fence use the same decision under the job lock. A confirmed
  stop or removal permanently excludes another start. Execution evidence
  is independent of this decision and survives every transition, including
  collection. The table applies on first contact and on every replay.
  S and F mean Stopped and Fenced with the best recorded evidence.
  A missing reply means retry from the durable row. A missing listing
  alone never proves absence for an accepted attempt.

| Journal and observation | Execution | Stop | Fence | Collect | Launch | Inspect |
| --- | --- | --- | --- | --- | --- | --- |
| No entry, no owned container | Never started | Seal, S | Seal, F | Not found | Admit once or refuse and seal | Absent |
| Fenced before acceptance | Never started | S | F | Clean outputs | Refuse | Absent |
| Accepted before start intent | Never started | Remove or prove absence, S | Same, F | Refuse a created container, not found if missing | Observe only | Created or absent |
| Accepted with start intent, including interrupted stopping | Unknown until evidence arrives | Stop live, remove created or indeterminate, or prove absence, S | Same, F | Only an exit or a collectible state permits removal | Observe only, refuse while stopping | Current state or absent |
| Accepted with confirmed start or exit, including interrupted stopping | Started | Confirm exit, remove indeterminate or prove absence, S | Same, F | Collect an exit or collectible state | Observe only, refuse while stopping | Current state, otherwise recorded confirmed exit if any |
| Removed | Recorded result | S | F | Clean outputs | Refuse | Absent |
| Collecting | Recorded result | Confirm exit or finish removal, S | Same, F | Resume removal and cleanup | Refuse | Retained state or absent |
| Cleanup failed | Recorded result | S | F | Retry cleanup | Refuse | Absent |
| Collected | Recorded result | S | F | Collected | Refuse | Absent |

  On a storage-full error during Stop or Fence, reread the journal and
  verify the accepted digest and full ID again. Try to stop a possible
  writer even if a control file could not be created. Leave
  the container in place and return `storage_full`. This reply releases
  no capacity. Free space and retry for a durable acknowledgement.

  Record start intent and the full ID before handing start to Docker.
  Persist stopping before releasing the launch lock for a mutation.
  Only a verified exit, successful non-forced removal by full ID or
  independent confirmation of absence permits acknowledgement. Preserve
  the late-create check through collection. An inconclusive probe or
  identity conflict still prevents acknowledgement.

  Record a successful start before inspecting its timestamps. Keep each
  confirmed endpoint and positive OOM evidence, even without an exit
  timestamp or when a later row, host probe or reply fails. An exit time
  from an unconfirmed row cannot release capacity if the next listing
  omits the container. A delayed start can run and exit between
  inspection and removal. Look for events for that full ID after removal.
  Matching start and die events can supply missing times independently.
  Only a complete create through destroy history without execution evidence
  can rule out a requested start. If history expired or the lookup failed,
  report unknown execution unless a run is already known. Never hold
  capacity for missing history after a confirmed removal. Event timestamps
  can differ from Inspect times.

- Collect accepts a matching exited, dead or removing container. If the
  state or mounts become unreadable, a confirmed exit in the journal
  also permits non-forced removal of the verified container. Collect records
  `Collecting` before `docker rm --volumes` and completion after output
  cleanup. A retry can finish cleanup even after the container vanished.
  Completed collection returns `collected` on repetition. Protocol 1 has
  no output retention switch. The last retained attempt's collection
  removes the job's shared output directory. Cleanup pins directories
  with `openat2`, restores owner permissions on worker-owned directories
  and unlinks entries relative to the parent descriptor. It never follows
  guest links or crosses mounts. The walk stores ancestor names and
  reopens the path component by component from a pinned parent on ascent.
  Descriptor use stays constant at any depth. Completed unlinks survive
  retries. Only an absent job root at the initial anchored lookup counts
  as already removed. Sync the pinned `outputs/` parent after the last
  unlink or an absence-only retry before recording `Collected`. A failed
  directory sync, a permission repair failure (including missing
  `/proc/self/fd`) or another filesystem failure records
  `CleanupFailed` and returns `output_cleanup_failed` with the attempt and
  OS error number when available. Fix the cause and retry Collect.
  Cached snapshots remain.

### Docker boundary and admission

`src/docker/cli.rs` in `tracti-jobs` constructs argv directly. The program
is `docker` or `TRACTI_DOCKER`, with a clean environment, private client
config and fixed local socket `unix:///var/run/docker.sock`. Use an exact
allowlist of trusted, locally installed images. The worker never pulls at
launch. It selects runc, the worker's effective uid and gid, no capabilities,
no new privileges, init, 256 PIDs, private IPC and cgroup namespaces and
bridge or no network. There is no host namespace, device or privileged
option. Restart and auto-removal are off. Memory and memory-plus-swap
are equal. Shared memory uses the resolved request. CPUs use a quota, or
1024 shares per requested CPU (capped at 262144) without quota for burst.
The image and argv follow an explicit end of options. Docker stop has
the requested grace period plus 30 seconds to return. Removal and log
retrieval each have 30 seconds. A one-shot local agent keeps helpers in
the exchange process group so scheduler shutdown also reaches them.
Standalone, persistent and remote agents give each helper its own group.
On success, failure or timeout the group owner kills remaining members
before reaping can release the leader PID. Reaping can finish separately.
A timeout cannot establish the outcome of an operation already submitted
to Docker.

`docker ps` always filters by both `tracti.worker` and `tracti.controller`.
The worker verifies those labels again in the listing before using a
full 64-digit hex id. Bound each listing row to 1 MiB. Inspect in groups
of at most 64 IDs, matching each returned row to its requested ID. If the
command fails, check each ID separately. Inspect must confirm the ID,
owner labels,
`tracti.job`, `tracti.attempt`, `tracti.digest`, expected name and journal
entry. A single-attempt lookup also filters by job and attempt. If
inspection exits unsuccessfully, a fresh owner-filtered listing must
confirm the id disappeared before the worker skips it. Unknown ownership,
malformed identity fields and conflicting labels fail the exchange.
After verifying identity, report an undecodable state or mount list as
`unconfirmed_status: "undecodable"` with the recorded reservation and no
resident credit. Stop and Fence still try to stop a possible writer by
its verified full ID. If the state remains unreadable after the stop,
require successful non-forced removal or independent proof of absence
before acknowledging it. Reconcile the other rows even if the damaged
row belongs to a finished job.
Unrecognized Docker states appear in `unconfirmed_status` and still count
against capacity. Keep explicit times on dead or removing containers for
recovery. Their status alone establishes neither endpoint. Fence and Collect can
target dead or removing containers by verified id for non-forced removal.
The worker can still service other jobs. The scheduler treats an
unconfirmed observation as uncertain even if it also contains timestamps.
If the row matches an active attempt, charge its full reservation and
allow other jobs to use the remaining capacity. Check that the same
reservation still covers the row after staging and before each send.
An unconfirmed row without an active reservation, including a retained
container for a finished job, blocks new placements on the whole node.
The result of create must agree with the filtered listing, inspection
and exact mount set before start. When a targeted listing comes up
empty on an accepted attempt, Stop, Fence and Collect independently
inspect the recorded full ID when available and the deterministic name.
Require explicit absence for each operand. Verify every positive lookup
against the attempt, journal ID if present and all five labels. A live
match must be stopped before cleanup. An inconclusive lookup leaves
recovery pending. Only this read-only inspection can use a name. Mutations
and log reads always use verified full IDs.

Bind mounts disable recursive submounts. Sources are a verified snapshot
at `/work` (also the working directory), `outputs/<job>/` at the requested
output path, and named policy paths. Source is read-only and outputs are
writable. Both policy and request must allow a writable volume. An
explicit write request against read-only policy is refused. Keep volume
roots and their parents trusted and stable throughout create. The worker
checks both original and canonical paths and excludes the Docker socket,
`~/.ssh`, `~/.config`, worker state and their ancestors and descendants.
It protects both the environment home and the account home returned by
`/usr/bin/getent passwd` for the effective uid. The lookup has 10 seconds
to return exactly one matching account record with an absolute home.
It canonicalizes each home before appending protected names, even if
those directories are absent. A dangling or unresolvable protected link
prevents the mount. Only regular files and directories qualify. Mount
fields containing CSV delimiters, quotes or line breaks are refused.

The effective CPU pool is capped at Docker's logical CPU count. Docker
must report Linux, runc and support for memory, swap, CPU quota, shares
and PID limits. After volume preparation, Docker info and GPU queries,
the worker samples anonymous memory in each matching container cgroup,
reads host pressure and MemAvailable, then samples the cgroups again.
Admission and inventory use the smaller resident count for each pair.
Either missing reading gives zero credit. A ten-second full memory
stall average of at least 1% or zero available memory pauses admission.
Docker info, host evidence and account lookup failures leave the worker
unavailable. Invalid pressure readings, including non-finite values, fail
closed. The two optional NVIDIA queries share a five-second deadline
independent of child reaping. A failed query gives no evidence for its fields.
Blank process rows are skipped. Missing runtime registration
means unavailable. Registration without qualification means unknown.
This phase advertises no allocatable GPU ids and never requests devices.
See [data sources](data-sources.md#linux-jobs-worker) for fields and units.

### Snapshot wire format

Send uncompressed tar as sequential chunks of the raw archive. Use
UTF-8 relative ustar paths, regular files and directories, with at least
two zero records at the end and only zero padding thereafter. Omit the
root entry and leading `./`. Directory names may end in one slash.
The SHA-256 covers every archive byte including padding. Identical ranges
can replay in `artifacts/<sha256>.part`. Only a verified
final chunk can publish a tree at `artifacts/<sha256>/` by atomic rename.
Sync regular files and every directory from the leaves to the staging
root before renaming it. Sync the publication parent after rename.
A per-digest lock protects chunk writes, verification and unpacking.
Each digest has its own temporary extraction directory. Accepted duplicate
ranges refresh partial age. After publication any chunk replay succeeds
under the digest lock and returns the usual final or intermediate
acknowledgement without starting another partial.

The worker checks raw headers and writes entries into a fresh private
directory. Absolute paths, empty or dot components, backslashes, all
links, special files, sparse files and extension records (including pax
and GNU long names) are rejected. File creation is exclusive. Only the
executable bit affects extraction. Ownership, timestamps and special
mode bits are discarded. Limits are 50 MiB each for the archive and
expanded file bytes, 16384 entries and 64 components per path.

### Secrets, logs and outputs

`secrets.toml` in the worker directory is a flat TOML map of names to
nonempty strings. The opened file must be regular, owned by the worker,
mode 0600, at most 1 MiB and opened without following a symlink.
The reader checks the file size and reads at most 1 MiB plus a single
overflow byte. Secret values are limited to 64 KiB each. The worker
rejects names that can control the Docker client, loader, locale,
program search, proxies or telemetry, including `LD_*`, `LC_*`,
`GCONV_PATH`, `GLIBC_TUNABLES`, `HTTP_PROXY` and `OTEL_*` regardless of
case. Only the create subprocess receives the values via its environment
and
`-e NAME`. Docker's container configuration therefore contains those
values. Treat Docker access as privileged. The worker only inspects
selected fields and never requests the environment.

The journal keeps names and the store's inode, device and change time
for secret-bearing attempts, including collected writers. Logs, output
chunks and manifest paths use the union of names for the job. The store
must match every recorded writer version. Replace the store atomically.
An in-place rewrite in the same filesystem timestamp tick can escape
detection. Literal matches fail closed when they overlap the requested
bytes, even across chunk boundaries. Adjacent matches entirely outside
the requested range leave it readable. Withhold only the overlapping
chunk and keep other chunks of the same file readable. Screening guards
against accidental disclosure in logs and outputs. It offers no defense
against a bearer holder, who can narrow requests to learn where a match
sits and read the file size and SHA-256 hash in the manifest, subject
to the usual hashing limits.
A literal match in a path withholds the manifest itself.

For a literal secret match in logs, an output chunk or a manifest path,
return the v1 agent reply `secret_withheld` without match details.
The queue maps it to a forbidden error naming only the kind of read.
Older workers cannot supply that reason. Fetch stops on refusal without publishing the
partial file. Earlier verified files can remain. A job can still disclose
credentials through transformed data, the network or Docker's own logs.
Trust the workload with every secret named in the job.

Every container uses the json-file driver with three 50 MiB log files.
The worker merges Docker's stdout and stderr, skips to the requested
offset and drains the rest with bounded memory. A failed command yields
no payload. Offsets refer to the currently retained stream and may shift
on rotation. Output reads and manifest traversal use Linux `openat2`
beneath the job's directory descriptor, rejecting symlinks, mount
crossings and multiply linked files. Pending directories are stored as
relative paths and reopened from the pinned root. Hashing stops at the
observed file size within the limits above. Read after exit for stable
contents.

Unit tests and CLI agents built with the integration suite's
`test-deadlines` feature use a fixed host sample of 16 GiB available and
zero memory stalls, including for opt-in BusyBox tests. Pressure tests
supply their own readings. Never deploy a test build.

The `jobs_local` CLI suite runs the scheduler in an isolated process,
uses the real agent transport and exercises foreground takeover, exit
statuses, cancellation, credential screening, verified downloads and
removal. Its opt-in real Docker test uses the already installed BusyBox
image. The CPU contract tests run with both the in-memory worker and a fake
Docker executable. The CLI suite exercises fresh agent processes. Set
`TRACTI_TEST_DOCKER=1` for its optional real BusyBox test. It uses a unique
controller label, serial containers and a cleanup guard. Every memory
kill must exit 137. Docker can miss both OOM signals, so the test requires
positive evidence for the exact container in at least one of up to three
fresh trials. Non-memory cases must have no positive OOM evidence.
