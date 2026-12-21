//! Compute jobs, independent of how they are drawn: the requests a jobs
//! view makes, the worker thread that answers them through a
//! [`JobsApi`] of its own (never the usage worker's), the queue's
//! grouping and order, and the wording of states, reasons, durations and
//! resources.
//!
//! Everything an orchestrator sends is untrusted text. [`clean`] and
//! [`LogTail`] turn control characters, bidirectional controls and invalid
//! bytes into visible escapes before anything reaches a text renderer.

pub mod sample;

use crate::plan::Tone;
use chrono::{DateTime, Duration, Utc};
use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Receiver, Sender};
use std::time::Duration as StdDuration;
use tracti_model::api::ApiResult;
use tracti_model::jobs::*;
use tracti_model::{ApiError, ApiErrorKind};

/// Name of the jobs worker thread.
pub const THREAD_NAME: &str = "tracti-jobs";
/// How often a client reloads the board while the jobs view is shown.
pub const BOARD_EVERY: StdDuration = StdDuration::from_secs(5);
/// How often the log of an open, running job is read again.
pub const LOG_EVERY: StdDuration = StdDuration::from_secs(2);
/// Finished jobs listed (and fetched in detail), newest first.
pub const RECENT: usize = 20;
/// Log text kept per open job; older lines are dropped first.
pub const LOG_KEEP: usize = 256 << 10;
/// Log bytes one request reads at most, so a long log never holds the
/// worker for long: the client asks again from where it stopped.
pub const LOG_READ: usize = 4 * MAX_CHUNK_BYTES as usize;

/// What a reply updates. One request in flight per slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Slot {
    /// Nodes, the queue and the details its rows need.
    Board,
    /// The selected job's detail.
    Detail,
    /// The selected job's log, from an offset.
    Log,
    /// A cancellation. Never superseded or dropped.
    Cancel,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    Board,
    Detail(JobId),
    Log {
        job: JobId,
        attempt: u32,
        offset: u64,
    },
    Cancel(JobId),
}

impl Request {
    pub fn slot(&self) -> Slot {
        match self {
            Request::Board => Slot::Board,
            Request::Detail(_) => Slot::Detail,
            Request::Log { .. } => Slot::Log,
            Request::Cancel(_) => Slot::Cancel,
        }
    }
}

/// The orchestrator's state as of `at`: nodes, every retained job in the
/// API's order, and the details of the jobs a queue row needs (active
/// ones that left the queue, and the [`RECENT`] finished ones).
#[derive(Debug, Clone, PartialEq)]
pub struct Board {
    pub at: DateTime<Utc>,
    pub nodes: Vec<JobNode>,
    pub jobs: Vec<Job>,
    pub details: BTreeMap<JobId, JobDetail>,
}

/// Log bytes read from `offset` up to `next_offset`.
#[derive(Debug, Clone, PartialEq)]
pub struct LogRead {
    pub job: JobId,
    pub attempt: u32,
    pub offset: u64,
    pub bytes: Vec<u8>,
    pub next_offset: u64,
    /// Caught up with what the worker has (a running job may write more).
    pub eof: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Payload {
    Board(Box<Board>),
    Detail(Box<JobDetail>),
    Log(LogRead),
    Cancelled(Box<Job>),
}

/// Why a request has no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// No orchestrator chosen.
    NotConfigured,
    /// No credential saved on this machine for the orchestrator `url`.
    NoCredential { url: String },
    /// The client or the orchestrator refused or failed (escaped text).
    Failed(String),
}

impl Problem {
    pub fn failed(e: &ApiError) -> Problem {
        Problem::Failed(clean(&crate::fmt::one_line(&e.message)))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub slot: Slot,
    pub generation: u64,
    pub result: Result<Payload, Problem>,
}

/// Builds the API. Runs on the jobs worker thread, and again after a
/// failed open or a refused credential, so a credential saved meanwhile
/// is picked up by the next request.
pub type Opener = Box<dyn FnMut() -> Result<Box<dyn JobsApi>, Problem> + Send>;

/// An API opened on demand, and the finished jobs' details already read.
pub struct Link {
    open: Opener,
    api: Option<Box<dyn JobsApi>>,
    cache: BTreeMap<JobId, JobDetail>,
}

impl Link {
    pub fn new(open: Opener) -> Link {
        Link {
            open,
            api: None,
            cache: BTreeMap::new(),
        }
    }

    /// Answer one request.
    pub fn run(&mut self, req: &Request) -> Result<Payload, Problem> {
        if self.api.is_none() {
            self.api = Some((self.open)()?);
        }
        let api = self.api.as_deref().expect("opened above");
        let result = match req {
            Request::Board => board(api, &mut self.cache).map(|b| Payload::Board(Box::new(b))),
            Request::Detail(id) => api.get(*id).map(|d| Payload::Detail(Box::new(d))),
            Request::Log {
                job,
                attempt,
                offset,
            } => read_log(api, *job, *attempt, *offset).map(Payload::Log),
            Request::Cancel(id) => api.cancel(*id).map(|j| Payload::Cancelled(Box::new(j))),
        };
        result.map_err(|e| {
            // A rotated or removed credential: read it again next time.
            if e.kind == ApiErrorKind::Forbidden {
                self.api = None;
            }
            Problem::failed(&e)
        })
    }
}

pub fn is_terminal(s: JobState) -> bool {
    use JobState::*;
    matches!(
        s,
        Cancelled | Succeeded | Failed | ManuallyLost | ForcedLost
    )
}

/// A job the API accepts a cancellation for that changes something.
pub fn can_cancel(s: JobState) -> bool {
    use JobState::*;
    matches!(s, Queued | Dispatching | Running | Uncertain)
}

/// Where a job is listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    /// Left the queue and not finished: dispatching, running, uncertain,
    /// cancel requested.
    Running,
    Queued,
    Finished,
}

pub fn group(s: JobState) -> Group {
    if s == JobState::Queued {
        Group::Queued
    } else if is_terminal(s) {
        Group::Finished
    } else {
        Group::Running
    }
}

/// The jobs a queue row needs in detail: every active job that left the
/// queue, and the [`RECENT`] newest finished ones.
pub fn detail_ids(jobs: &[Job]) -> Vec<JobId> {
    let mut finished: Vec<JobId> = jobs
        .iter()
        .filter(|j| group(j.state) == Group::Finished)
        .map(|j| j.id)
        .collect();
    finished.sort_by(|a, b| b.cmp(a));
    finished.truncate(RECENT);
    let mut ids: Vec<JobId> = jobs
        .iter()
        .filter(|j| group(j.state) == Group::Running)
        .map(|j| j.id)
        .chain(finished)
        .collect();
    ids.sort();
    ids
}

fn board(api: &dyn JobsApi, cache: &mut BTreeMap<JobId, JobDetail>) -> ApiResult<Board> {
    let nodes = api.nodes()?;
    let jobs = api.list()?;
    let mut details = BTreeMap::new();
    for id in detail_ids(&jobs) {
        let state = jobs.iter().find(|j| j.id == id).map(|j| j.state);
        // A finished job's detail does not change: read it once.
        if let Some(d) = cache.get(&id)
            && Some(d.job.state) == state
        {
            details.insert(id, d.clone());
            continue;
        }
        match api.get(id) {
            Ok(d) => {
                details.insert(id, d);
            }
            // Removed between the listing and now.
            Err(e) if e.kind == ApiErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    *cache = details
        .iter()
        .filter(|(_, d)| is_terminal(d.job.state))
        .map(|(id, d)| (*id, d.clone()))
        .collect();
    Ok(Board {
        at: Utc::now(),
        nodes,
        jobs,
        details,
    })
}

fn read_log(api: &dyn JobsApi, job: JobId, attempt: u32, offset: u64) -> ApiResult<LogRead> {
    let mut bytes = Vec::new();
    let mut at = offset;
    let mut eof = false;
    while bytes.len() < LOG_READ {
        let chunk = api.logs(
            job,
            &LogQuery {
                attempt,
                offset: at,
                limit: MAX_CHUNK_BYTES,
            },
        )?;
        if chunk.bytes.len() > MAX_CHUNK_BYTES as usize
            || at.checked_add(chunk.bytes.len() as u64) != Some(chunk.next_offset)
        {
            return Err(ApiError::internal("invalid log chunk"));
        }
        at = chunk.next_offset;
        let empty = chunk.bytes.is_empty();
        bytes.extend(chunk.bytes);
        if chunk.eof {
            eof = true;
            break;
        }
        if empty {
            return Err(ApiError::internal("log read made no progress"));
        }
    }
    Ok(LogRead {
        job,
        attempt,
        offset,
        bytes,
        next_offset: at,
        eof,
    })
}

/// Requests waiting for the worker: every cancellation in order, then the
/// newest request per slot.
#[derive(Debug, Default)]
pub struct Queue {
    cancels: Vec<(u64, Request)>,
    rest: BTreeMap<Slot, (u64, Request)>,
}

impl Queue {
    pub fn push(&mut self, generation: u64, req: Request) {
        match req.slot() {
            Slot::Cancel => self.cancels.push((generation, req)),
            slot => {
                self.rest.insert(slot, (generation, req));
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.cancels.is_empty() && self.rest.is_empty()
    }

    /// Cancellations first, then the detail and log (small, and what the
    /// user is looking at), then the board.
    pub fn pop(&mut self) -> Option<(u64, Request)> {
        if !self.cancels.is_empty() {
            return Some(self.cancels.remove(0));
        }
        for slot in [Slot::Detail, Slot::Log, Slot::Board] {
            if let Some(r) = self.rest.remove(&slot) {
                return Some(r);
            }
        }
        None
    }
}

fn panic_text(p: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        s.to_string()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".into()
    }
}

/// The jobs worker loop: opens the API on this thread (through `open`),
/// answers requests, and calls `wake` after each reply. Exits when the
/// client drops its request sender or reply receiver.
pub fn serve(
    open: Opener,
    requests: Receiver<(u64, Request)>,
    replies: Sender<Reply>,
    wake: impl Fn(),
) {
    let mut link = Link::new(open);
    let mut queue = Queue::default();
    loop {
        if queue.is_empty() {
            match requests.recv() {
                Ok((g, r)) => queue.push(g, r),
                Err(_) => return,
            }
        }
        for (g, r) in requests.try_iter() {
            queue.push(g, r);
        }
        let Some((generation, req)) = queue.pop() else {
            continue;
        };
        let result = match catch_unwind(AssertUnwindSafe(|| link.run(&req))) {
            Ok(r) => r,
            Err(p) => {
                // Open the API again for the next request.
                link.api = None;
                Err(Problem::Failed(format!(
                    "internal error: {}",
                    panic_text(p)
                )))
            }
        };
        let reply = Reply {
            slot: req.slot(),
            generation,
            result,
        };
        if replies.send(reply).is_err() {
            return;
        }
        wake();
    }
}

// ------------------------------------------------------------ the queue

/// One queue row: a job and its last attempt, when its detail was read.
#[derive(Debug, Clone, Copy)]
pub struct Row<'a> {
    pub job: &'a Job,
    pub attempt: Option<&'a Attempt>,
}

impl Row<'_> {
    pub fn group(&self) -> Group {
        group(self.job.state)
    }
}

/// The queue in display order: running (API order), queued (API order),
/// then at most [`RECENT`] finished jobs, the latest to finish first.
#[derive(Debug, Default)]
pub struct Lists<'a> {
    pub running: Vec<Row<'a>>,
    pub queued: Vec<Row<'a>>,
    pub finished: Vec<Row<'a>>,
}

impl<'a> Lists<'a> {
    pub fn rows(&self) -> impl Iterator<Item = &Row<'a>> {
        self.running
            .iter()
            .chain(&self.queued)
            .chain(&self.finished)
    }

    pub fn is_empty(&self) -> bool {
        self.running.is_empty() && self.queued.is_empty() && self.finished.is_empty()
    }
}

/// When a finished job finished: its last attempt's exit, else its last
/// event.
pub fn finished_at(job: &Job, detail: Option<&JobDetail>) -> Option<DateTime<Utc>> {
    let d = detail?;
    d.attempts
        .last()
        .and_then(|a| a.exit.as_ref().map(|e| e.finished_at))
        .or_else(|| d.events.last().map(|e| e.at))
        .or(Some(job.submitted_at))
}

pub fn lists(board: &Board) -> Lists<'_> {
    let mut l = Lists::default();
    let mut finished = Vec::new();
    for job in &board.jobs {
        let detail = board.details.get(&job.id);
        let row = Row {
            job,
            attempt: detail.and_then(|d| d.attempts.last()),
        };
        match group(job.state) {
            Group::Running => l.running.push(row),
            Group::Queued => l.queued.push(row),
            Group::Finished => {
                if detail.is_some() {
                    finished.push((finished_at(job, detail), row));
                }
            }
        }
    }
    finished.sort_by(|(a, ra), (b, rb)| b.cmp(a).then(rb.job.id.cmp(&ra.job.id)));
    l.finished = finished.into_iter().take(RECENT).map(|(_, r)| r).collect();
    l
}

/// Running (every job that left the queue and is not finished) and
/// queued counts.
pub fn counts(board: &Board) -> (usize, usize) {
    let n = |g| board.jobs.iter().filter(|j| group(j.state) == g).count();
    (n(Group::Running), n(Group::Queued))
}

// ------------------------------------------------------------ the nodes

/// What a node can do, as the orchestrator last saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Condition {
    Ready,
    /// Paused by its owner: running jobs continue, nothing new is placed.
    Draining,
    /// Placement blocked, for the API's reason.
    Blocked(PendingReason),
}

impl Condition {
    pub fn of(n: &JobNode) -> Condition {
        match (n.blocked, n.draining) {
            (Some(r), _) => Condition::Blocked(r),
            (None, true) => Condition::Draining,
            (None, false) => Condition::Ready,
        }
    }

    pub fn text(self) -> &'static str {
        match self {
            Condition::Ready => "ready",
            Condition::Draining => "draining",
            Condition::Blocked(r) => reason(r),
        }
    }

    pub fn tone(self) -> Tone {
        match self {
            Condition::Ready => Tone::Normal,
            Condition::Draining => Tone::Faint,
            Condition::Blocked(_) => Tone::Warn,
        }
    }
}

/// Resources held by a node's active attempts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reserved {
    pub cpus: u32,
    pub memory: u64,
    pub gpus: usize,
    pub jobs: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NodeRow {
    pub name: String,
    pub condition: Condition,
    pub last_contact: Option<DateTime<Utc>>,
    pub reserved: Reserved,
}

/// One row per enrolled node (in the API's order), with what its active
/// attempts reserve. The API does not report capacity yet.
pub fn nodes(board: &Board) -> Vec<NodeRow> {
    board
        .nodes
        .iter()
        .map(|n| {
            let mut r = Reserved::default();
            for j in board
                .jobs
                .iter()
                .filter(|j| group(j.state) == Group::Running)
            {
                let Some(a) = board.details.get(&j.id).and_then(|d| d.attempts.last()) else {
                    continue;
                };
                if a.node == n.name && a.worker_id == n.worker_id {
                    r.cpus += a.reservation.cpus;
                    r.memory += a.reservation.memory;
                    r.gpus += a.reservation.devices.len();
                    r.jobs += 1;
                }
            }
            NodeRow {
                name: clean(&n.name),
                condition: Condition::of(n),
                last_contact: n.last_contact,
                reserved: r,
            }
        })
        .collect()
}

// -------------------------------------------------------------- wording

/// A job state, as a person says it.
pub fn state_text(s: JobState) -> &'static str {
    use JobState::*;
    match s {
        Queued => "queued",
        Dispatching => "starting",
        Running => "running",
        Uncertain => "uncertain",
        CancelRequested => "cancelling",
        Cancelled => "cancelled",
        Succeeded => "succeeded",
        Failed => "failed",
        ManuallyLost => "lost",
        ForcedLost => "lost (forced)",
    }
}

/// Accent while it runs; warn while its outcome is open; danger for a
/// failure or a loss; faint once it no longer matters.
pub fn state_tone(s: JobState) -> Tone {
    use JobState::*;
    match s {
        Dispatching | Running => Tone::Normal,
        Uncertain | CancelRequested => Tone::Warn,
        Failed | ManuallyLost | ForcedLost => Tone::Danger,
        Queued | Cancelled | Succeeded => Tone::Faint,
    }
}

/// An attempt state, as a person says it.
pub fn attempt_text(s: AttemptState) -> &'static str {
    use AttemptState::*;
    match s {
        Dispatching => "starting",
        NotSent => "not sent",
        Running => "running",
        Uncertain => "uncertain",
        CancelRequested => "cancelling",
        Cancelled => "cancelled",
        Succeeded => "succeeded",
        Failed => "failed",
        ManuallyLost => "lost",
        ForcedLost => "lost (forced)",
    }
}

/// Why a job waits or a node takes no placements: the API's names with
/// word boundaries, as `tracti jobs` prints them.
pub fn reason(r: PendingReason) -> &'static str {
    use PendingReason::*;
    match r {
        AwaitingTick => "awaiting tick",
        NoEligibleNode => "no eligible node",
        Disabled => "disabled",
        Draining => "draining",
        Unreachable => "unreachable",
        ControllerMismatch => "controller mismatch",
        ProtocolMismatch => "protocol mismatch",
        InventoryConflict => "inventory conflict",
        Policy => "policy",
        Pressured => "pressured",
        CpuPool => "cpu pool",
        MemoryPool => "memory pool",
        FreeMemory => "free memory",
        GpuEvidence => "gpu evidence",
        GpuBusy => "gpu busy",
        SubmitterLimit => "submitter limit",
        BypassLimit => "bypass limit",
        ArtifactMissing => "artifact missing",
    }
}

pub fn priority_text(p: Priority) -> &'static str {
    match p {
        Priority::High => "high",
        Priority::Normal => "normal",
        Priority::Low => "low",
        Priority::Idle => "idle",
    }
}

/// Binary sizes as job files write them: `512 MiB`, `4 GiB`, `1.5 GiB`.
pub fn size(bytes: u64) -> String {
    for (scale, unit) in [
        (1u64 << 40, "TiB"),
        (1 << 30, "GiB"),
        (1 << 20, "MiB"),
        (1 << 10, "KiB"),
    ] {
        if bytes >= scale {
            return if bytes.is_multiple_of(scale) {
                format!("{} {unit}", bytes / scale)
            } else {
                format!("{:.1} {unit}", bytes as f64 / scale as f64)
            };
        }
    }
    format!("{bytes} B")
}

fn cpus(n: u32) -> String {
    if n == 1 {
        "1 CPU".into()
    } else {
        format!("{n} CPUs")
    }
}

fn gpus(n: usize) -> String {
    if n == 1 {
        "1 GPU".into()
    } else {
        format!("{n} GPUs")
    }
}

/// `2 CPUs · 4 GiB`, and GPUs when any.
pub fn resources(r: &Resources) -> String {
    let mut s = format!("{} · {}", cpus(r.cpus), size(r.memory));
    if r.gpus > 0 {
        s.push_str(&format!(" · {}", gpus(r.gpus as usize)));
    }
    s
}

/// A job's full request: `2 CPUs · 4 GiB · 1 GiB shared · burst`.
pub fn resources_long(r: &Resources) -> String {
    let mut s = format!(
        "{} · {} · {} shared",
        cpus(r.cpus),
        size(r.memory),
        size(r.shm_bytes())
    );
    if r.gpus > 0 {
        s.push_str(&format!(" · {}", gpus(r.gpus as usize)));
    }
    if r.burst {
        s.push_str(" · burst");
    }
    s
}

/// A node's reservations as table figures (the headers name the unit):
/// CPUs, memory, GPUs.
pub fn reserved_parts(r: &Reserved) -> (String, String, String) {
    let memory = if r.memory == 0 {
        "0".into()
    } else {
        size(r.memory)
    };
    (r.cpus.to_string(), memory, r.gpus.to_string())
}

/// A duration to the second: `42s`, `3m 12s`, `2h 05m`, `3d 4h`.
pub fn duration(d: Duration) -> String {
    let s = d.num_seconds().max(0);
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else if s < 172_800 {
        format!("{}h {:02}m", s / 3600, (s % 3600) / 60)
    } else {
        format!("{}d {}h", s / 86_400, (s % 86_400) / 3600)
    }
}

/// A row's time: how long it has waited (queued), run (running) or ran
/// (finished).
pub fn time_text(row: &Row, now: DateTime<Utc>) -> String {
    let started = row
        .attempt
        .and_then(|a| a.started_at.or(Some(a.dispatched_at)));
    match row.group() {
        Group::Queued => duration(now - row.job.submitted_at),
        Group::Running => started.map_or_else(|| "–".into(), |t| duration(now - t)),
        Group::Finished => {
            let end = row
                .attempt
                .and_then(|a| a.exit.as_ref())
                .map(|e| e.finished_at);
            match (row.attempt.and_then(|a| a.started_at), end) {
                (Some(a), Some(b)) => duration(b - a),
                _ => "–".into(),
            }
        }
    }
}

/// `exit 0`, `exit 1`, `exit 137 · OOM` (killed out of memory, on
/// positive evidence only).
pub fn exit_text(e: &ExitStatus) -> String {
    if e.oom {
        format!("exit {} · OOM", e.code)
    } else {
        format!("exit {}", e.code)
    }
}

/// What the out-of-memory evidence says, as `tracti jobs show` does.
pub fn oom_text(e: &ExitStatus) -> &'static str {
    match (e.oom, e.oom_evidence) {
        (true, OomEvidence::Inspect) => "OOM (inspect)",
        (true, OomEvidence::Event) => "OOM (event)",
        (true, OomEvidence::Unknown) => "OOM",
        (false, _) => "OOM unknown",
    }
}

/// A finished row's result: its exit, or what happened instead.
pub fn result_text(row: &Row) -> Option<String> {
    if let Some(e) = row.attempt.and_then(|a| a.exit.as_ref()) {
        return Some(exit_text(e));
    }
    use JobState::*;
    match row.job.state {
        Failed => Some("no exit".into()),
        ManuallyLost | ForcedLost => Some("lost".into()),
        _ => None,
    }
}

pub fn collection_text(c: Collection) -> String {
    match c {
        Collection::Retained => "retained".into(),
        Collection::Collected => "collected".into(),
        Collection::OutputCleanupFailed { errno } => format!(
            "cleanup failed{}, retry pending",
            errno.map(|n| format!(" (errno {n})")).unwrap_or_default()
        ),
    }
}

/// The project a job is listed under, as the CLI shows it.
pub fn project(job: &Job) -> String {
    clean(
        job.resolved
            .spec
            .project
            .as_deref()
            .unwrap_or(&job.context.project),
    )
}

/// The attempt whose log can be read: the last one, once it started or
/// exited.
pub fn log_attempt(d: &JobDetail) -> Option<u32> {
    let a = d.attempts.last()?;
    (a.started_at.is_some() || a.exit.is_some()).then_some(a.id.number)
}

// ------------------------------------------------------------ escaping

/// Characters never handed to a text renderer as themselves: controls
/// (except newline and tab), every format character (Unicode general
/// category Cf: bidirectional embeddings, overrides, isolates and marks,
/// zero-width characters, the byte order mark, invisible operators, tag
/// characters, …), and line or paragraph separators.
fn hostile(ch: char) -> bool {
    (ch.is_control() && !matches!(ch, '\n' | '\t'))
        || is_format(ch)
        || matches!(ch, '\u{2028}' | '\u{2029}')
}

/// Unicode general category Cf (format), as of Unicode 16.
fn is_format(ch: char) -> bool {
    matches!(
        ch,
        '\u{00ad}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061c}'
            | '\u{06dd}'
            | '\u{070f}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08e2}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{110bd}'
            | '\u{110cd}'
            | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0001}'
            | '\u{e0020}'..='\u{e007f}'
    )
}

fn push_char(out: &mut String, ch: char) {
    if hostile(ch) {
        out.extend(ch.escape_default());
    } else {
        out.push(ch);
    }
}

/// Untrusted text (a job name, a node, an error) with every hostile
/// character as a visible escape, and newlines and tabs too: one line.
pub fn clean(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '\n' | '\t') {
            out.extend(ch.escape_default());
        } else {
            push_char(&mut out, ch);
        }
    }
    out
}

/// Escape `data` into `out`: printable text, newlines and tabs as they
/// are, hostile characters as `\u{…}` and invalid bytes as `\xNN`. An
/// incomplete UTF-8 sequence at the end stays in `data` for the next
/// chunk, unless `eof`. Returns how many bytes were consumed.
pub fn escape_into(out: &mut String, data: &mut Vec<u8>, eof: bool) -> usize {
    let mut pos = 0;
    while pos < data.len() {
        let (text, error) = match std::str::from_utf8(&data[pos..]) {
            Ok(s) => (s, None),
            Err(e) => (
                std::str::from_utf8(&data[pos..pos + e.valid_up_to()]).expect("valid prefix"),
                Some(e),
            ),
        };
        for ch in text.chars() {
            push_char(out, ch);
        }
        pos += text.len();
        if let Some(e) = error {
            if e.error_len().is_none() && !eof {
                break;
            }
            let len = e.error_len().unwrap_or(data.len() - pos);
            for byte in &data[pos..pos + len] {
                out.push_str(&format!("\\x{byte:02x}"));
            }
            pos += len;
        }
    }
    data.drain(..pos);
    pos
}

/// The tail of one attempt's log, escaped, at most [`LOG_KEEP`] bytes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LogTail {
    pub job: Option<JobId>,
    pub attempt: u32,
    /// Where the next read starts.
    pub offset: u64,
    pub text: String,
    /// Bytes of an unfinished UTF-8 sequence, kept for the next chunk.
    carry: Vec<u8>,
    /// Caught up with the worker as of the last read.
    pub eof: bool,
    /// Older text was dropped to stay within [`LOG_KEEP`].
    pub trimmed: bool,
    /// At least one read was applied.
    pub read: bool,
}

impl LogTail {
    pub fn new(job: JobId, attempt: u32) -> LogTail {
        LogTail {
            job: Some(job),
            attempt,
            ..Default::default()
        }
    }

    /// Apply a read; false (and nothing changes) unless it continues
    /// this tail from its offset.
    pub fn apply(&mut self, r: &LogRead) -> bool {
        if self.job != Some(r.job) || self.attempt != r.attempt || self.offset != r.offset {
            return false;
        }
        self.carry.extend_from_slice(&r.bytes);
        escape_into(&mut self.text, &mut self.carry, false);
        self.offset = r.next_offset;
        self.eof = r.eof;
        self.read = true;
        self.trim();
        true
    }

    /// Flush an unfinished sequence once the job is over.
    pub fn finish(&mut self) {
        escape_into(&mut self.text, &mut self.carry, true);
        self.trim();
    }

    fn trim(&mut self) {
        if self.text.len() <= LOG_KEEP {
            return;
        }
        let mut cut = self.text.len() - LOG_KEEP;
        while !self.text.is_char_boundary(cut) {
            cut += 1;
        }
        // Start on a whole line when one begins soon after the cut.
        if let Some(nl) = self.text[cut..].find('\n')
            && nl < 4096
        {
            cut += nl + 1;
        }
        self.text.drain(..cut);
        self.trimmed = true;
    }

    /// The last `n` lines.
    pub fn last_lines(&self, n: usize) -> Vec<&str> {
        let text = self.text.strip_suffix('\n').unwrap_or(&self.text);
        if text.is_empty() {
            return Vec::new();
        }
        let mut lines: Vec<&str> = text.rsplit('\n').take(n).collect();
        lines.reverse();
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::sample::SampleJobs;
    use super::*;

    fn opened(s: &SampleJobs) -> Link {
        let s = s.clone();
        Link::new(Box::new(
            move || Ok(Box::new(s.clone()) as Box<dyn JobsApi>),
        ))
    }

    fn board_of(link: &mut Link) -> Board {
        match link.run(&Request::Board) {
            Ok(Payload::Board(b)) => *b,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_queue_lists_running_then_queued_in_api_order_then_recent_finished() {
        let s = SampleJobs::new(Utc::now());
        let b = board_of(&mut opened(&s));
        let l = lists(&b);
        let ids = |rows: &[Row]| rows.iter().map(|r| r.job.id.0).collect::<Vec<_>>();
        assert!(l.running.iter().all(|r| r.group() == Group::Running));
        assert!(!l.running.is_empty() && !l.queued.is_empty() && !l.finished.is_empty());
        // Queued keep the API's order (submission order here).
        let api_order: Vec<u64> = b
            .jobs
            .iter()
            .filter(|j| j.state == JobState::Queued)
            .map(|j| j.id.0)
            .collect();
        assert_eq!(ids(&l.queued), api_order);
        // Finished: the latest to finish first.
        let ends: Vec<_> = l
            .finished
            .iter()
            .map(|r| finished_at(r.job, b.details.get(&r.job.id)))
            .collect();
        assert!(ends.windows(2).all(|w| w[0] >= w[1]), "{ends:?}");
        assert_eq!(counts(&b).0, l.running.len());
    }

    #[test]
    fn only_recent_finished_jobs_are_fetched_and_finished_details_are_cached() {
        let s = SampleJobs::new(Utc::now());
        s.add_finished(RECENT + 5);
        let mut link = opened(&s);
        let b = board_of(&mut link);
        let finished = b
            .details
            .values()
            .filter(|d| is_terminal(d.job.state))
            .count();
        assert_eq!(finished, RECENT);
        assert!(
            b.details.values().all(|d| d.job.state != JobState::Queued),
            "queued jobs need no detail"
        );
        let gets = s.gets();
        board_of(&mut link);
        let running = b
            .jobs
            .iter()
            .filter(|j| group(j.state) == Group::Running)
            .count();
        assert_eq!(
            s.gets() - gets,
            running,
            "finished details come from the cache"
        );
    }

    #[test]
    fn a_queued_job_says_why_it_waits_and_nodes_sum_their_reservations() {
        let s = SampleJobs::new(Utc::now());
        let b = board_of(&mut opened(&s));
        let l = lists(&b);
        let waiting: Vec<_> = l.queued.iter().filter_map(|r| r.job.pending).collect();
        assert!(waiting.contains(&PendingReason::CpuPool));
        assert_eq!(reason(PendingReason::CpuPool), "cpu pool");
        let n = nodes(&b);
        let desk = n.iter().find(|n| n.name == "desk").unwrap();
        assert_eq!(desk.condition, Condition::Ready);
        assert!(desk.reserved.jobs >= 1 && desk.reserved.cpus >= 1);
        assert!(n.iter().any(|n| n.condition == Condition::Draining));
        assert!(
            n.iter()
                .any(|n| n.condition == Condition::Blocked(PendingReason::Unreachable))
        );
    }

    #[test]
    fn hostile_log_bytes_become_visible_escapes_even_split_across_chunks() {
        let id = JobId(1);
        let mut tail = LogTail::new(id, 1);
        let bytes = "ok\n\x1b[31mred\x1b[0m \u{202e}cba \u{7}\u{200b}\u{feff}é\r\n"
            .as_bytes()
            .to_vec();
        // Split inside the two-byte é.
        let split = bytes.iter().position(|&b| b == 0xc3).unwrap() + 1;
        let read = |offset: u64, part: &[u8]| LogRead {
            job: id,
            attempt: 1,
            offset,
            bytes: part.to_vec(),
            next_offset: offset + part.len() as u64,
            eof: false,
        };
        assert!(tail.apply(&read(0, &bytes[..split])));
        assert!(!tail.text.contains('é'));
        assert!(tail.apply(&read(split as u64, &bytes[split..])));
        assert!(!tail.apply(&read(0, b"again")), "only from its offset");
        let mut invalid = vec![0xff, b'\n', 0xc3];
        tail.carry.append(&mut invalid);
        tail.finish();
        assert!(!tail.text.chars().any(hostile), "{:?}", tail.text);
        assert!(tail.text.contains("\\u{1b}[31mred"));
        assert!(tail.text.contains("\\u{202e}cba"));
        assert!(tail.text.contains("\\u{7}\\u{200b}\\u{feff}é\\r\n"));
        assert!(tail.text.ends_with("\\xff\n\\xc3"));
        assert_eq!(tail.last_lines(2), vec!["\\xff", "\\xc3"]);
        assert_eq!(clean("a\u{2066}b\nc"), "a\\u{2066}b\\nc");
        // Every format character (Cf), not only the bidirectional ones.
        assert_eq!(
            clean("a\u{200b}b\u{feff}c\u{ad}d"),
            "a\\u{200b}b\\u{feff}c\\u{ad}d"
        );
        for ch in [
            '\u{ad}',
            '\u{600}',
            '\u{605}',
            '\u{6dd}',
            '\u{70f}',
            '\u{890}',
            '\u{8e2}',
            '\u{180e}',
            '\u{200b}',
            '\u{200d}',
            '\u{2060}',
            '\u{2064}',
            '\u{206a}',
            '\u{206f}',
            '\u{feff}',
            '\u{fff9}',
            '\u{fffb}',
            '\u{110bd}',
            '\u{110cd}',
            '\u{13430}',
            '\u{1343f}',
            '\u{1bca0}',
            '\u{1d173}',
            '\u{1d17a}',
            '\u{e0001}',
            '\u{e0020}',
            '\u{e007f}',
        ] {
            assert!(hostile(ch), "{ch:?} is escaped");
        }
        // Ordinary text around them stays as it is.
        for ch in ['é', '中', '\u{2065}', '\u{fffc}', '\u{1f600}', '\u{e0080}'] {
            assert!(!hostile(ch), "{ch:?} is shown");
        }
    }

    #[test]
    fn a_log_tail_keeps_a_bounded_tail_on_line_boundaries() {
        let id = JobId(1);
        let mut tail = LogTail::new(id, 1);
        let line = format!("{}\n", "x".repeat(99));
        let mut offset = 0;
        for _ in 0..(LOG_KEEP / 100) * 3 {
            let r = LogRead {
                job: id,
                attempt: 1,
                offset,
                bytes: line.as_bytes().to_vec(),
                next_offset: offset + 100,
                eof: false,
            };
            assert!(tail.apply(&r));
            offset += 100;
        }
        assert!(tail.text.len() <= LOG_KEEP);
        assert!(tail.trimmed);
        assert!(tail.text.starts_with('x'), "starts on a whole line");
        assert_eq!(tail.last_lines(3).len(), 3);
    }

    #[test]
    fn a_log_read_follows_offsets_and_refuses_an_inconsistent_chunk() {
        let s = SampleJobs::new(Utc::now());
        let mut link = opened(&s);
        let running = s.running_job();
        let first = match link.run(&Request::Log {
            job: running,
            attempt: 1,
            offset: 0,
        }) {
            Ok(Payload::Log(r)) => r,
            other => panic!("{other:?}"),
        };
        assert!(first.eof && first.next_offset == first.bytes.len() as u64);
        s.append_log(running, b"more\n");
        let next = match link.run(&Request::Log {
            job: running,
            attempt: 1,
            offset: first.next_offset,
        }) {
            Ok(Payload::Log(r)) => r,
            other => panic!("{other:?}"),
        };
        assert_eq!(next.bytes, b"more\n");
        s.corrupt_logs();
        assert!(matches!(
            link.run(&Request::Log {
                job: running,
                attempt: 1,
                offset: 0
            }),
            Err(Problem::Failed(m)) if m.contains("invalid log chunk")
        ));
    }

    #[test]
    fn cancellations_are_never_coalesced_and_run_first() {
        let mut q = Queue::default();
        q.push(1, Request::Board);
        q.push(2, Request::Cancel(JobId(4)));
        q.push(3, Request::Board);
        q.push(4, Request::Cancel(JobId(5)));
        q.push(5, Request::Detail(JobId(4)));
        let order: Vec<u64> = std::iter::from_fn(|| q.pop().map(|(g, _)| g)).collect();
        assert_eq!(order, vec![2, 4, 5, 3]);
    }

    #[test]
    fn a_failed_open_is_retried_and_a_refused_credential_reopens() {
        let tries = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let s = SampleJobs::new(Utc::now());
        let t = tries.clone();
        let mut link = Link::new(Box::new(move || {
            if t.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                Err(Problem::NoCredential {
                    url: "http://q:7878".into(),
                })
            } else {
                Ok(Box::new(s.clone()) as Box<dyn JobsApi>)
            }
        }));
        assert!(matches!(
            link.run(&Request::Board),
            Err(Problem::NoCredential { .. })
        ));
        assert!(link.run(&Request::Board).is_ok());
        assert_eq!(tries.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn wording_of_sizes_durations_and_exits() {
        assert_eq!(size(4 << 30), "4 GiB");
        assert_eq!(size(1536 << 20), "1.5 GiB");
        assert_eq!(duration(Duration::seconds(192)), "3m 12s");
        assert_eq!(duration(Duration::seconds(7300)), "2h 01m");
        let e = ExitStatus {
            code: 137,
            oom: true,
            oom_evidence: OomEvidence::Event,
            finished_at: Utc::now(),
        };
        assert_eq!(exit_text(&e), "exit 137 · OOM");
        assert_eq!(oom_text(&e), "OOM (event)");
    }
}
