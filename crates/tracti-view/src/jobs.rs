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
/// Finished jobs listed, the latest to finish first.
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
    /// Whether a credential is saved for the orchestrator.
    Credential,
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
    /// Whether a credential is saved, from this machine's files alone: no
    /// name lookup and no connection. Also drops the open client, so the
    /// next real request uses a credential saved meanwhile.
    Credential,
}

impl Request {
    pub fn slot(&self) -> Slot {
        match self {
            Request::Board => Slot::Board,
            Request::Detail(_) => Slot::Detail,
            Request::Log { .. } => Slot::Log,
            Request::Cancel(_) => Slot::Cancel,
            Request::Credential => Slot::Credential,
        }
    }
}

/// The orchestrator's state as of `at`: nodes, the active jobs and the
/// [`RECENT`] latest finished ones in the API's order, and, from an older
/// orchestrator that sends no summaries, the details a queue row needs.
#[derive(Debug, Clone, PartialEq)]
pub struct Board {
    pub at: DateTime<Utc>,
    pub nodes: Vec<JobNode>,
    pub jobs: Vec<Job>,
    /// Read only for jobs listed without a summary (an older server).
    pub details: BTreeMap<JobId, JobDetail>,
}

impl Board {
    /// A job's last attempt: from its summary, else its detail.
    pub fn last_attempt<'a>(&'a self, job: &'a Job) -> Option<&'a Attempt> {
        match &job.summary {
            Some(s) => s.last_attempt.as_ref(),
            None => self.details.get(&job.id).and_then(|d| d.attempts.last()),
        }
    }

    /// Whether a row can show the job's node, times and result.
    pub fn knows(&self, job: &Job) -> bool {
        job.summary.is_some() || self.details.contains_key(&job.id)
    }
}

/// Log bytes read from `start` up to `next_offset`, asked for from
/// `offset`. A first read (`offset` 0) of a log longer than [`LOG_KEEP`]
/// starts near its end instead, when the server reports the length.
#[derive(Debug, Clone, PartialEq)]
pub struct LogRead {
    pub job: JobId,
    pub attempt: u32,
    pub offset: u64,
    /// The retained stream shrank during this read. Restart from zero.
    pub rotated: bool,
    /// Where `bytes` begin: `offset`, or later for a log opened at its tail.
    pub start: u64,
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
    /// A usable credential is saved. Says nothing of the orchestrator.
    CredentialSaved,
}

/// Why a request has no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// No orchestrator chosen.
    NotConfigured,
    /// No credential saved on this machine for the orchestrator `url`.
    NoCredential { url: String },
    /// A transient failure. The request can be retried.
    Unavailable(String),
    /// The client or the orchestrator refused or failed (escaped text).
    Failed(String),
}

impl Problem {
    pub fn failed(e: &ApiError) -> Problem {
        let message = clean(&crate::fmt::one_line(&e.message));
        match e.kind {
            ApiErrorKind::Unavailable => Problem::Unavailable(message),
            _ => Problem::Failed(message),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub slot: Slot,
    pub generation: u64,
    pub result: Result<Payload, Problem>,
}

type Open = Box<dyn FnMut() -> Result<Box<dyn JobsApi>, Problem> + Send>;
type Saved = Box<dyn FnMut() -> Result<(), Problem> + Send>;

/// How the worker reaches an orchestrator. Both parts run on the jobs
/// worker thread.
pub struct Access {
    open: Open,
    saved: Saved,
}

impl Access {
    /// `open` builds the API on the first real request, and again after a
    /// failed open or a refused credential, so a credential saved meanwhile
    /// is picked up. It may look the orchestrator up. `saved` says whether
    /// a credential is saved and must stay offline.
    pub fn new(
        open: impl FnMut() -> Result<Box<dyn JobsApi>, Problem> + Send + 'static,
        saved: impl FnMut() -> Result<(), Problem> + Send + 'static,
    ) -> Access {
        Access {
            open: Box::new(open),
            saved: Box::new(saved),
        }
    }
}

/// An API opened on demand, and the finished jobs' details already read.
pub struct Link {
    access: Access,
    api: Option<Box<dyn JobsApi>>,
    cache: BTreeMap<JobId, JobDetail>,
}

impl Link {
    pub fn new(access: Access) -> Link {
        Link {
            access,
            api: None,
            cache: BTreeMap::new(),
        }
    }

    /// Answer one request.
    pub fn run(&mut self, req: &Request) -> Result<Payload, Problem> {
        if *req == Request::Credential {
            self.api = None;
            (self.access.saved)()?;
            return Ok(Payload::CredentialSaved);
        }
        if self.api.is_none() {
            self.api = Some((self.access.open)()?);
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
            Request::Credential => unreachable!("answered above"),
        };
        result.map_err(|e| {
            // A rotated or removed credential: read it again next time. A
            // log read is also forbidden when the worker withholds a secret
            // value. If the credential is refused, the next board says so.
            if e.kind == ApiErrorKind::Forbidden && req.slot() != Slot::Log {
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

/// The one listing a board asks for: every active job, and the
/// [`RECENT`] latest to finish, in the API's order.
pub fn board_query() -> JobListQuery {
    JobListQuery {
        states: Vec::new(),
        finished_limit: Some(RECENT as u32),
        newest_first: false,
    }
}

/// The jobs a queue row needs in detail, from an older orchestrator whose
/// listing has no summaries: every active job that left the queue, and
/// the [`RECENT`] newest finished ones. None when summaries are present.
pub fn detail_ids(jobs: &[Job]) -> Vec<JobId> {
    let bare = |j: &&Job| j.summary.is_none();
    let mut finished: Vec<JobId> = jobs
        .iter()
        .filter(bare)
        .filter(|j| group(j.state) == Group::Finished)
        .map(|j| j.id)
        .collect();
    finished.sort_by(|a, b| b.cmp(a));
    finished.truncate(RECENT);
    let mut ids: Vec<JobId> = jobs
        .iter()
        .filter(bare)
        .filter(|j| group(j.state) == Group::Running)
        .map(|j| j.id)
        .chain(finished)
        .collect();
    ids.sort();
    ids
}

/// Nodes and one filtered listing. Only an older orchestrator, whose
/// listing carries no summaries, costs a `get` per active or recent row
/// (finished ones read once, then cached).
fn board(api: &dyn JobsApi, cache: &mut BTreeMap<JobId, JobDetail>) -> ApiResult<Board> {
    let nodes = api.nodes()?;
    let jobs = api.list_filtered(&board_query())?;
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

fn chunk(api: &dyn JobsApi, job: JobId, attempt: u32, at: u64) -> ApiResult<LogChunk> {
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
    Ok(chunk)
}

/// Read on from `offset`, at most [`LOG_READ`] bytes. A first read
/// (`offset` 0) of a log the server says is longer than [`LOG_KEEP`]
/// jumps to its last [`LOG_KEEP`] bytes; without a length it reads from
/// the start.
fn read_log(api: &dyn JobsApi, job: JobId, attempt: u32, offset: u64) -> ApiResult<LogRead> {
    let mut bytes = Vec::new();
    let mut at = offset;
    let mut start = offset;
    let mut eof = false;
    while bytes.len() < LOG_READ {
        let c = chunk(api, job, attempt, at)?;
        if c.total.is_some_and(|len| len < at) {
            // Even earlier chunks in this batch may predate rotation.
            // Return the reset before asking the worker for more, so a
            // failed reread cannot leave stale text or a stale cursor.
            return Ok(LogRead {
                job,
                attempt,
                offset,
                rotated: true,
                start: 0,
                bytes: Vec::new(),
                next_offset: 0,
                eof: false,
            });
        }
        if at == 0
            && !c.eof
            && let Some(total) = c.total
            && total > LOG_KEEP as u64
        {
            // Skip to the tail; this first chunk is dropped.
            at = total - LOG_KEEP as u64;
            start = at;
            continue;
        }
        at = c.next_offset;
        let empty = c.bytes.is_empty();
        bytes.extend(c.bytes);
        if c.eof {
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
        rotated: false,
        start,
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

    /// Cancellations first, then the credential check (so what follows uses
    /// a newly saved one), the detail and log (small, and what the user is
    /// looking at), then the board.
    pub fn pop(&mut self) -> Option<(u64, Request)> {
        if !self.cancels.is_empty() {
            return Some(self.cancels.remove(0));
        }
        for slot in [Slot::Credential, Slot::Detail, Slot::Log, Slot::Board] {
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

/// The jobs worker loop: opens the API on this thread (through `access`),
/// answers requests, and calls `wake` after each reply. Exits when the
/// client drops its request sender or reply receiver.
pub fn serve(
    access: Access,
    requests: Receiver<(u64, Request)>,
    replies: Sender<Reply>,
    wake: impl Fn(),
) {
    let mut link = Link::new(access);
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

/// One queue row: a job and its last attempt (from its summary, or its
/// detail from an older orchestrator).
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

/// When a finished job finished: as its summary says, else its last
/// attempt's exit or its last event (an older orchestrator's detail).
pub fn finished_at(board: &Board, job: &Job) -> Option<DateTime<Utc>> {
    if let Some(s) = &job.summary {
        return s.finished_at.or(Some(job.submitted_at));
    }
    let d = board.details.get(&job.id)?;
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
        let row = Row {
            job,
            attempt: board.last_attempt(job),
        };
        match group(job.state) {
            Group::Running => l.running.push(row),
            Group::Queued => l.queued.push(row),
            Group::Finished => {
                if board.knows(job) {
                    finished.push((finished_at(board, job), row));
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
    /// A forced loss waits for the worker to confirm its fence; nothing is
    /// placed until it does.
    FencePending,
    /// Placement blocked, for the API's reason.
    Blocked(PendingReason),
}

impl Condition {
    pub fn of(n: &JobNode) -> Condition {
        if n.fence_pending {
            return Condition::FencePending;
        }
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
            Condition::FencePending => "fence pending",
            Condition::Blocked(r) => reason(r),
        }
    }

    pub fn tone(self) -> Tone {
        match self {
            Condition::Ready => Tone::Normal,
            Condition::Draining => Tone::Faint,
            Condition::FencePending | Condition::Blocked(_) => Tone::Warn,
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

/// What a node offers the scheduler, as its last inventory reported:
/// CPUs, memory, and the GPUs in its pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capacity {
    pub cpus: u32,
    pub memory: u64,
    pub gpus: usize,
}

impl Capacity {
    pub fn of(c: &NodeCapacity) -> Capacity {
        Capacity {
            cpus: c.cpus,
            memory: c.memory,
            gpus: c.gpus.iter().filter(|g| g.in_pool).count(),
        }
    }
}

/// How current the orchestrator's facts about a node are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Facts {
    /// None yet, or an older orchestrator.
    Unknown,
    /// From a probe made for this reply.
    Live,
    /// Stored when the scheduler last learned them.
    Stored(DateTime<Utc>),
}

impl Facts {
    pub fn of(n: &JobNode) -> Facts {
        match &n.probe {
            None => Facts::Unknown,
            Some(p) => p.observed_at.map_or(Facts::Live, Facts::Stored),
        }
    }

    /// Stored more than 5 seconds after `now`: the clocks disagree and no
    /// age can be given. Less than that is ordinary drift and reads as
    /// `0s ago`. The CLI's `inventory_age` uses the same limit.
    fn skewed(self, now: DateTime<Utc>) -> bool {
        matches!(self, Facts::Stored(at) if at - now > chrono::TimeDelta::seconds(5))
    }

    /// `3s ago`, `4m ago`, `clock skew`, `live`, or `–`.
    pub fn text(self, now: DateTime<Utc>) -> String {
        match self {
            Facts::Unknown => "–".into(),
            Facts::Live => "live".into(),
            Facts::Stored(_) if self.skewed(now) => "clock skew".into(),
            Facts::Stored(at) => format!("{} ago", crate::fmt::span(now - at)),
        }
    }

    pub fn tone(self, now: DateTime<Utc>) -> Tone {
        if self.skewed(now) {
            Tone::Warn
        } else {
            Tone::Faint
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct NodeRow {
    pub name: String,
    pub condition: Condition,
    pub last_contact: Option<DateTime<Utc>>,
    pub reserved: Reserved,
    /// None from an older orchestrator, or before the node reported.
    pub capacity: Option<Capacity>,
    pub facts: Facts,
    /// Why its enrollment or probe failed (escaped text).
    pub diagnostic: Option<String>,
    /// What Tailscale SSH changes, for a worker reached through it.
    pub notice: Option<&'static str>,
}

/// One row per enrolled node (in the API's order): what it reserves, as
/// the orchestrator reports it or else summed from its active attempts,
/// and its capacity when reported.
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
                let Some(a) = board.last_attempt(j) else {
                    continue;
                };
                if a.node == n.name && a.worker_id == n.worker_id {
                    r.cpus += a.reservation.cpus;
                    r.memory += a.reservation.memory;
                    r.gpus += a.reservation.devices.len();
                    r.jobs += 1;
                }
            }
            if let Some(res) = &n.reserved {
                r.cpus = res.cpus;
                r.memory = res.memory;
                r.gpus = res.devices.len();
            }
            NodeRow {
                name: clean(&n.name),
                condition: Condition::of(n),
                last_contact: n.last_contact,
                reserved: r,
                capacity: n.capacity.as_ref().map(Capacity::of),
                facts: Facts::of(n),
                diagnostic: n
                    .probe
                    .as_ref()
                    .and_then(|p| p.diagnostic.as_deref())
                    .map(|d| clean(&crate::fmt::one_line(d)))
                    .filter(|d| !d.is_empty()),
                notice: n
                    .probe
                    .as_ref()
                    .is_some_and(|p| p.tailscale_ssh)
                    .then_some(NodeProbe::TAILSCALE_NOTICE),
            }
        })
        .collect()
}

/// A share of a node's capacity in percent (0 when it has none).
pub fn pct(used: u64, of: u64) -> f64 {
    if of == 0 {
        0.0
    } else {
        used as f64 * 100.0 / of as f64
    }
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

/// Reserved against capacity as table figures: `6/16`, `16/64 GiB`
/// (one unit when both share it), `1/2`.
pub fn reserved_of(r: &Reserved, c: &Capacity) -> (String, String, String) {
    let memory = match (
        size(r.memory).split_once(' '),
        size(c.memory).split_once(' '),
    ) {
        _ if r.memory == 0 => format!("0/{}", size(c.memory)),
        (Some((a, ua)), Some((b, ub))) if ua == ub => format!("{a}/{b} {ub}"),
        _ => format!("{}/{}", size(r.memory), size(c.memory)),
    };
    (
        format!("{}/{}", r.cpus, c.cpus),
        memory,
        format!("{}/{}", r.gpus, c.gpus),
    )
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

/// Prints the registration line. Run on the orchestrator.
pub const REGISTRATION_COMMAND: &str = "tracti jobs token";

/// The command that saves a registration line, read from its standard
/// input, for the orchestrator `url`. The address is one word to a POSIX
/// shell whatever it contains (brackets, quotes, `$`).
pub fn register_command(url: &str) -> String {
    format!(
        "tracti jobs remote add '{}'",
        clean(url).replace('\'', r"'\''")
    )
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

#[cfg(test)]
use tracti_model::jobs::text::hostile;
pub use tracti_model::jobs::text::{clean, escape_into};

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
    /// The worker reported a shorter log during this attempt.
    pub rotated: bool,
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
        if r.rotated {
            *self = Self::new(r.job, r.attempt);
            self.rotated = true;
            return true;
        }
        if r.start < r.offset {
            return false;
        }
        let mut bytes = &r.bytes[..];
        if r.start > r.offset {
            // Opened near the end of a long log: what came before is not
            // shown, and the text starts on a whole line (or at least a
            // whole character).
            self.text.clear();
            self.carry.clear();
            self.trimmed = true;
            bytes = match bytes.iter().position(|&b| b == b'\n') {
                Some(nl) if nl < 4096 => &bytes[nl + 1..],
                _ => {
                    let lead = bytes.iter().take_while(|&&b| b & 0xc0 == 0x80).count();
                    &bytes[lead..]
                }
            };
        }
        self.carry.extend_from_slice(bytes);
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
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};

    fn opened(s: &SampleJobs) -> Link {
        Link::new(s.access())
    }

    /// Access to `s`, counting how often its client is opened.
    fn counted(s: &SampleJobs) -> (Access, Arc<AtomicUsize>) {
        let opens = Arc::new(AtomicUsize::new(0));
        let (s, n) = (s.clone(), opens.clone());
        let open = move || {
            n.fetch_add(1, SeqCst);
            Ok(Box::new(s.clone()) as Box<dyn JobsApi>)
        };
        (Access::new(open, || Ok(())), opens)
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
        let ends: Vec<_> = l.finished.iter().map(|r| finished_at(&b, r.job)).collect();
        assert!(ends.windows(2).all(|w| w[0] >= w[1]), "{ends:?}");
        assert_eq!(counts(&b).0, l.running.len());
    }

    #[test]
    fn a_board_is_one_listing_with_summaries_and_no_gets() {
        let s = SampleJobs::new(Utc::now());
        s.add_finished(RECENT + 5);
        let mut link = opened(&s);
        let b = board_of(&mut link);
        assert_eq!((s.lists(), s.gets()), (1, 0), "nodes and one listing");
        assert!(b.details.is_empty());
        let finished = b.jobs.iter().filter(|j| j.state.finished()).count();
        assert_eq!(finished, RECENT, "the listing is limited");
        let l = lists(&b);
        assert_eq!(l.finished.len(), RECENT);
        // Rows still show node, time and result, from the summaries.
        assert!(l.running.iter().all(|r| r.attempt.is_some()));
        assert!(l.finished.iter().any(|r| result_text(r).is_some()));
        board_of(&mut link);
        assert_eq!((s.lists(), s.gets()), (2, 0));
    }

    #[test]
    fn an_older_orchestrator_costs_a_bounded_get_per_row_with_finished_ones_cached() {
        let s = SampleJobs::new(Utc::now()).legacy();
        s.add_finished(RECENT + 5);
        let mut link = opened(&s);
        let b = board_of(&mut link);
        assert!(b.jobs.iter().all(|j| j.summary.is_none()));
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
        let running = b
            .jobs
            .iter()
            .filter(|j| group(j.state) == Group::Running)
            .count();
        assert_eq!(s.gets(), running + RECENT);
        let l = lists(&b);
        assert_eq!(l.finished.len(), RECENT);
        assert!(l.running.iter().all(|r| r.attempt.is_some()));
        let gets = s.gets();
        board_of(&mut link);
        assert_eq!(
            s.gets() - gets,
            running,
            "finished details come from the cache"
        );
        // Without reported capacity, nodes sum their active attempts.
        let n = nodes(&b);
        assert!(n.iter().all(|n| n.capacity.is_none()));
        let desk = n.iter().find(|n| n.name == "desk").unwrap();
        assert_eq!((desk.reserved.cpus, desk.reserved.jobs), (6, 1));
    }

    #[test]
    fn nodes_show_reserved_against_capacity_and_a_pending_fence() {
        let s = SampleJobs::new(Utc::now());
        let b = board_of(&mut opened(&s));
        let n = nodes(&b);
        let desk = n.iter().find(|n| n.name == "desk").unwrap();
        let cap = desk.capacity.expect("reported");
        assert_eq!((cap.cpus, cap.memory, cap.gpus), (16, 64 << 30, 1));
        assert_eq!(
            reserved_of(&desk.reserved, &cap),
            ("6/16".into(), "16/64 GiB".into(), "0/1".into())
        );
        assert_eq!(pct(6, 16), 37.5);
        assert_eq!(pct(1, 0), 0.0);
        let gpu = n.iter().find(|n| n.name == "gpu-box").unwrap();
        assert!(gpu.capacity.is_none(), "an older worker reports none");
        let spare = n.iter().find(|n| n.name == "spare").unwrap();
        assert_eq!(spare.condition, Condition::FencePending);
        assert_eq!(spare.condition.text(), "fence pending");
        assert_eq!(spare.condition.tone(), Tone::Warn);
        let c = Capacity {
            cpus: 4,
            memory: 16 << 30,
            gpus: 0,
        };
        let r = Reserved {
            memory: 512 << 20,
            ..Default::default()
        };
        assert_eq!(reserved_of(&r, &c).1, "512 MiB/16 GiB");
        assert_eq!(reserved_of(&Reserved::default(), &c).1, "0/16 GiB");
    }

    #[test]
    fn a_long_log_opens_at_its_tail_unless_its_length_is_unknown() {
        let line = |i: usize| format!("line {i:06} {}\n", "x".repeat(88));
        let log: String = (0..10_000).map(line).collect();
        let total = log.len();
        assert!(total > 3 * LOG_KEEP);
        for legacy in [false, true] {
            let s = SampleJobs::new(Utc::now());
            let s = if legacy { s.legacy() } else { s };
            let job = s.running_job();
            s.set_log(job, log.clone().into_bytes());
            let mut link = opened(&s);
            let r = match link.run(&Request::Log {
                job,
                attempt: 1,
                offset: 0,
            }) {
                Ok(Payload::Log(r)) => r,
                other => panic!("{other:?}"),
            };
            let mut tail = LogTail::new(job, 1);
            assert!(tail.apply(&r));
            if legacy {
                // From the start, LOG_READ at a time.
                assert_eq!((r.start, r.next_offset), (0, LOG_READ as u64));
                assert!(!r.eof && tail.text.starts_with("line 000000"));
            } else {
                assert_eq!(r.start, (total - LOG_KEEP) as u64);
                assert!(r.eof && r.next_offset == total as u64);
                // One dropped first chunk, then the tail.
                assert_eq!(s.log_bytes(), MAX_CHUNK_BYTES as usize + LOG_KEEP);
                assert!(tail.trimmed && tail.text.starts_with("line "));
                assert!(tail.text.ends_with(&line(9_999)));
                // Following continues from the end.
                s.append_log(job, b"more\n");
                let next = match link.run(&Request::Log {
                    job,
                    attempt: 1,
                    offset: tail.offset,
                }) {
                    Ok(Payload::Log(r)) => r,
                    other => panic!("{other:?}"),
                };
                assert!(tail.apply(&next));
                assert_eq!(tail.last_lines(1), vec!["more"]);
            }
        }
        // A short log is read from its start either way.
        let s = SampleJobs::new(Utc::now());
        let job = s.running_job();
        match opened(&s).run(&Request::Log {
            job,
            attempt: 1,
            offset: 0,
        }) {
            Ok(Payload::Log(r)) => assert!(r.start == 0 && r.eof),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_credential_check_never_opens_the_client_but_the_next_request_reopens_it() {
        let saved = Arc::new(AtomicBool::new(false));
        let (mut access, opens) = counted(&SampleJobs::new(Utc::now()));
        let sv = saved.clone();
        access.saved = Box::new(move || {
            if sv.load(SeqCst) {
                Ok(())
            } else {
                Err(Problem::NoCredential {
                    url: "https://q:7879".into(),
                })
            }
        });
        let mut link = Link::new(access);
        assert!(matches!(
            link.run(&Request::Credential),
            Err(Problem::NoCredential { .. })
        ));
        saved.store(true, SeqCst);
        assert_eq!(link.run(&Request::Credential), Ok(Payload::CredentialSaved));
        assert_eq!(opens.load(SeqCst), 0, "an open may look a host up");
        assert!(link.run(&Request::Board).is_ok());
        assert!(link.run(&Request::Board).is_ok());
        assert_eq!(opens.load(SeqCst), 1, "opened once");
        // Saved again: the next board uses the new credential.
        assert!(link.run(&Request::Credential).is_ok());
        assert_eq!(opens.load(SeqCst), 1);
        assert!(link.run(&Request::Board).is_ok());
        assert_eq!(opens.load(SeqCst), 2);
        let mut q = Queue::default();
        q.push(1, Request::Board);
        q.push(2, Request::Credential);
        assert_eq!(q.pop().map(|(g, _)| g), Some(2), "before the board");
    }

    #[test]
    fn a_withheld_log_says_so_and_is_not_taken_for_a_refused_credential() {
        let s = SampleJobs::new(Utc::now());
        let (access, opens) = counted(&s);
        let mut link = Link::new(access);
        let log = Request::Log {
            job: s.running_job(),
            attempt: 1,
            offset: 0,
        };
        s.fail_logs(Some(ApiError::forbidden(
            "worker withheld logs containing a literal secret\u{202e}",
        )));
        assert_eq!(
            link.run(&log),
            Err(Problem::Failed(
                r"worker withheld logs containing a literal secret\u{202e}".into()
            ))
        );
        assert!(link.run(&Request::Board).is_ok());
        assert_eq!(opens.load(SeqCst), 1, "the client stays open");
        // A refused board is about the credential: open a new client.
        s.fail(Some(ApiError::forbidden("denied")));
        assert!(link.run(&Request::Board).is_err());
        s.fail(None);
        assert!(link.run(&Request::Board).is_ok());
        assert_eq!(opens.load(SeqCst), 2);
    }

    #[test]
    fn facts_say_their_age_and_more_than_five_seconds_ahead_is_clock_skew() {
        let now = Utc::now();
        let ago = |ms| Facts::Stored(now - Duration::milliseconds(ms));
        for ms in [-60_000, -6000, -5001] {
            assert_eq!(ago(ms).text(now), "clock skew", "{ms} ms");
            assert_eq!(ago(ms).tone(now), Tone::Warn);
        }
        for (ms, want) in [
            (-5000, "0s ago"),
            (-1000, "0s ago"),
            (-1, "0s ago"),
            (0, "0s ago"),
            (999, "0s ago"),
            (3000, "3s ago"),
            (240_000, "4m ago"),
            (3 * 3_600_000, "3h ago"),
        ] {
            assert_eq!(ago(ms).text(now), want);
            assert_eq!(ago(ms).tone(now), Tone::Faint);
        }
        assert_eq!(Facts::Live.text(now), "live");
        assert_eq!(Facts::Unknown.text(now), "–");
    }

    #[test]
    fn nodes_carry_their_facts_diagnostic_and_tailscale_notice() {
        let now = Utc::now();
        let s = SampleJobs::new(now);
        let mut b = board_of(&mut opened(&s));
        let rows = nodes(&b);
        let row = |name: &str| rows.iter().find(|n| n.name == name).unwrap();
        assert_eq!(row("desk").facts.text(now), "3s ago");
        assert_eq!((&row("desk").diagnostic, row("desk").notice), (&None, None));
        assert_eq!(row("spare").facts.text(now), "clock skew");
        let gpu = row("gpu-box");
        assert_eq!(gpu.facts.text(now), "3h ago");
        assert_eq!(gpu.diagnostic.as_deref(), Some(NodeProbe::AGENT_ERROR));
        assert_eq!(gpu.notice, Some(NodeProbe::TAILSCALE_NOTICE));
        // Whatever a server sends as a diagnostic is one escaped line.
        let probe = |d: &str| {
            Some(NodeProbe {
                diagnostic: Some(d.into()),
                ..Default::default()
            })
        };
        b.nodes[0].probe = probe("no\nroute \u{1b}[2J\u{202e}");
        b.nodes[1].probe = probe(" \n");
        b.nodes[2].probe = None;
        let rows = nodes(&b);
        assert_eq!(
            rows[0].diagnostic.as_deref(),
            Some(r"no route \u{1b}[2J\u{202e}")
        );
        assert_eq!(rows[0].facts, Facts::Live, "a probe with no stored time");
        assert_eq!(rows[1].diagnostic, None);
        assert_eq!(rows[2].facts, Facts::Unknown);
    }

    #[test]
    fn the_register_command_is_one_quoted_word_for_any_address() {
        assert_eq!(
            register_command("https://desk:7879"),
            "tracti jobs remote add 'https://desk:7879'"
        );
        assert_eq!(
            register_command("https://[::1]:7879"),
            "tracti jobs remote add 'https://[::1]:7879'"
        );
        assert_eq!(register_command("a'b"), r"tracti jobs remote add 'a'\''b'");
        assert!(!register_command("a\n\u{1b}b").contains(['\n', '\u{1b}']));
        // As a shell reads it back.
        #[cfg(unix)]
        for url in [
            "https://[::1]:7879",
            "a'b",
            "'; echo x; '",
            "$(id) `id` \"*",
        ] {
            let command = register_command(url);
            let arg = command.strip_prefix("tracti jobs remote add ").unwrap();
            let out = std::process::Command::new("/bin/sh")
                .args(["-c", &format!("printf '<%s>' {arg}")])
                .output()
                .unwrap();
            assert_eq!(String::from_utf8_lossy(&out.stdout), format!("<{url}>"));
        }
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
        assert_eq!(desk.reserved.cpus, 6, "as the orchestrator reports");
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
            rotated: false,
            start: offset,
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
                rotated: false,
                start: offset,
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
    fn a_sample_log_past_eof_keeps_the_requested_offset() {
        let sample = SampleJobs::new(Utc::now());
        let id = sample.running_job();
        sample.set_log(id, b"last\n".to_vec());
        let query = LogQuery::length(1);
        let chunk = sample.logs(id, &query).unwrap();
        assert!(chunk.valid_for(&query));
        assert_eq!(chunk.total, Some(5));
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
    fn a_failed_open_is_retried() {
        let tries = Arc::new(AtomicUsize::new(0));
        let s = SampleJobs::new(Utc::now());
        let t = tries.clone();
        let open = move || {
            if t.fetch_add(1, SeqCst) == 0 {
                Err(Problem::NoCredential {
                    url: "https://q:7879".into(),
                })
            } else {
                Ok(Box::new(s.clone()) as Box<dyn JobsApi>)
            }
        };
        let mut link = Link::new(Access::new(open, || Ok(())));
        assert!(matches!(
            link.run(&Request::Board),
            Err(Problem::NoCredential { .. })
        ));
        assert!(link.run(&Request::Board).is_ok());
        assert_eq!(tries.load(SeqCst), 2);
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
