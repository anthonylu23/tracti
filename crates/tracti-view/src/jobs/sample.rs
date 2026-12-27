//! A synthetic orchestrator for headless scenes and tests: four nodes
//! (with and without reported capacity, one waiting for a fence, one with
//! a diagnostic and reached through Tailscale SSH), running, queued and
//! finished jobs, and a log with hostile bytes. Every name and line here
//! is made up; nothing comes from a real job.
//!
//! By default it answers as a current orchestrator: listings carry
//! summaries and honour the query, nodes report capacity and reservations,
//! and log chunks their length. [`SampleJobs::legacy`] makes it answer as
//! an older one that sends none of these.
//!
//! Clones share one state, so a test keeps a handle while the worker owns
//! another, and can make the orchestrator fail, add jobs or write logs.

use chrono::{DateTime, Duration, Utc};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use tracti_model::ApiError;
use tracti_model::api::ApiResult;
use tracti_model::jobs::*;

#[derive(Default)]
struct State {
    nodes: Vec<JobNode>,
    jobs: Vec<JobDetail>,
    logs: BTreeMap<(JobId, u32), Vec<u8>>,
    fail: Option<ApiError>,
    fail_logs: Option<ApiError>,
    corrupt_logs: bool,
    legacy: bool,
    gets: usize,
    lists: usize,
    log_bytes: usize,
    cancels: Vec<JobId>,
}

#[derive(Clone, Default)]
pub struct SampleJobs {
    state: Arc<Mutex<State>>,
}

fn spec(name: &str, project: &str, cpus: u32, gib: u64, priority: Priority) -> JobSpec {
    JobSpec {
        name: name.into(),
        project: Some(project.into()),
        tags: vec!["sample".into()],
        image: "busybox".into(),
        source: Default::default(),
        command: vec!["sh".into(), "-c".into(), "echo sample".into()],
        env: Default::default(),
        secrets: Vec::new(),
        resources: Resources {
            cpus,
            memory: gib << 30,
            shm: None,
            gpus: 0,
            burst: false,
            min_free_vram: 0,
        },
        placement: Default::default(),
        priority,
        volumes: Vec::new(),
        outputs: "/outputs".into(),
        network: Network::None,
        grace_period: 30,
    }
}

fn node(name: &str, ago_secs: i64, now: DateTime<Utc>) -> JobNode {
    JobNode {
        capacity: Some(NodeCapacity {
            cpus: 16,
            memory: 64 << 30,
            gpus: Vec::new(),
        }),
        reserved: None,
        fence_pending: false,
        generation: 1,
        probe: Some(NodeProbe {
            observed_at: Some(now - Duration::seconds(ago_secs)),
            reachable: true,
            ..Default::default()
        }),
        name: name.into(),
        worker_id: format!("worker-{name}"),
        ssh: if name == "desk" {
            "local".into()
        } else {
            format!("me@{name}")
        },
        command: None,
        draining: false,
        last_contact: Some(now - Duration::seconds(ago_secs)),
        blocked: None,
    }
}

/// A job, with an attempt on `node` when it left the queue.
struct Make<'a> {
    id: u64,
    name: &'a str,
    project: &'a str,
    cpus: u32,
    gib: u64,
    priority: Priority,
    state: JobState,
    pending: Option<PendingReason>,
    node: Option<&'a str>,
    submitted: DateTime<Utc>,
    started: Option<DateTime<Utc>>,
    exit: Option<(i32, bool, DateTime<Utc>)>,
}

fn make(m: Make) -> JobDetail {
    let spec = spec(m.name, m.project, m.cpus, m.gib, m.priority);
    let job = Job {
        summary: None,
        id: JobId(m.id),
        resolved: ResolvedJob {
            spec: spec.clone(),
            artifact: None,
            digest: format!("{:064x}", m.id),
        },
        context: SubmissionContext {
            transport: Some(SubmissionTransport::Local),
            submitter: OWNER.into(),
            machine: "desk".into(),
            project: m.project.into(),
            tags: Vec::new(),
            session: None,
            rex_pane: None,
        },
        submitted_at: m.submitted,
        state: m.state,
        pending: m.pending,
        bypasses: 0,
    };
    let mut events = vec![JobEvent {
        loss_evidence: None,
        at: m.submitted,
        state: JobState::Queued,
        attempt: None,
        reason: None,
    }];
    let mut attempts = Vec::new();
    if let Some(node) = m.node {
        let id = AttemptId {
            job: JobId(m.id),
            number: 1,
        };
        let attempt_state = match m.state {
            JobState::Dispatching => AttemptState::Dispatching,
            JobState::Running => AttemptState::Running,
            JobState::Uncertain => AttemptState::Uncertain,
            JobState::CancelRequested => AttemptState::CancelRequested,
            JobState::Cancelled => AttemptState::Cancelled,
            JobState::Succeeded => AttemptState::Succeeded,
            JobState::ManuallyLost => AttemptState::ManuallyLost,
            JobState::ForcedLost => AttemptState::ForcedLost,
            JobState::Failed | JobState::Queued => AttemptState::Failed,
        };
        let dispatched = m.started.unwrap_or(m.submitted) - Duration::seconds(2);
        events.push(JobEvent {
            loss_evidence: None,
            at: dispatched,
            state: JobState::Dispatching,
            attempt: Some(id),
            reason: None,
        });
        if let Some(t) = m.started {
            events.push(JobEvent {
                loss_evidence: None,
                at: t,
                state: JobState::Running,
                attempt: Some(id),
                reason: None,
            });
        }
        let exit = m.exit.map(|(code, oom, at)| ExitStatus {
            code,
            oom,
            oom_evidence: if oom {
                OomEvidence::Inspect
            } else {
                OomEvidence::Unknown
            },
            finished_at: at,
        });
        if let Some(e) = &exit {
            events.push(JobEvent {
                loss_evidence: None,
                at: e.finished_at,
                state: m.state,
                attempt: Some(id),
                reason: None,
            });
        }
        attempts.push(Attempt {
            id,
            node: node.into(),
            worker_id: format!("worker-{node}"),
            digest: job.resolved.digest.clone(),
            reservation: Reservation {
                cpus: m.cpus,
                memory: m.gib << 30,
                devices: Vec::new(),
            },
            state: attempt_state,
            refusal: None,
            fence_pending: false,
            dispatched_at: dispatched,
            started_at: m.started,
            exit,
        });
    } else if let Some(r) = m.pending {
        events.push(JobEvent {
            loss_evidence: None,
            at: m.submitted + Duration::seconds(2),
            state: JobState::Queued,
            attempt: None,
            reason: Some(r),
        });
    }
    JobDetail {
        job,
        attempts,
        events,
        collection: Collection::Retained,
        removal_requested: false,
        resolution_requested: None,
    }
}

impl SampleJobs {
    /// The sample queue as of `now`.
    pub fn new(now: DateTime<Utc>) -> SampleJobs {
        let m = |s: i64| now - Duration::minutes(s);
        let mut desk = node("desk", 3, now);
        desk.capacity = Some(NodeCapacity {
            cpus: 16,
            memory: 64 << 30,
            gpus: vec![NodeGpu {
                in_pool: true,
                uuid: "GPU-sample-0".into(),
                name: Some("Sample GPU".into()),
            }],
        });
        let mut build = node("build", 7, now);
        build.draining = true;
        build.capacity = Some(NodeCapacity {
            cpus: 8,
            memory: 32 << 30,
            gpus: Vec::new(),
        });
        // An older worker: no inventory, so no capacity to compare with.
        let mut gpu = node("gpu-box", 3 * 3600, now);
        gpu.blocked = Some(PendingReason::Unreachable);
        gpu.capacity = None;
        gpu.probe = Some(NodeProbe {
            observed_at: gpu.last_contact,
            diagnostic: Some(NodeProbe::AGENT_ERROR.into()),
            tailscale_ssh: true,
            ..Default::default()
        });
        // A forced loss whose fence the worker has not confirmed yet.
        let mut spare = node("spare", 40, now);
        spare.fence_pending = true;
        // The orchestrator's clock ran ahead when it stored these facts.
        spare.probe = Some(NodeProbe {
            observed_at: Some(now + Duration::minutes(2)),
            reachable: true,
            ..Default::default()
        });
        spare.blocked = Some(PendingReason::InventoryConflict);
        spare.capacity = Some(NodeCapacity {
            cpus: 4,
            memory: 16 << 30,
            gpus: Vec::new(),
        });
        let jobs = vec![
            make(Make {
                id: 1,
                name: "prepare-dataset",
                project: "vision",
                cpus: 2,
                gib: 4,
                priority: Priority::Normal,
                state: JobState::Succeeded,
                pending: None,
                node: Some("desk"),
                submitted: m(190),
                started: Some(m(189)),
                exit: Some((0, false, m(151))),
            }),
            make(Make {
                id: 2,
                name: "sweep-lr-0.1",
                project: "vision",
                cpus: 4,
                gib: 8,
                priority: Priority::Normal,
                state: JobState::Failed,
                pending: None,
                node: Some("build"),
                submitted: m(120),
                started: Some(m(118)),
                exit: Some((137, true, m(64))),
            }),
            make(Make {
                id: 3,
                name: "lint-notebooks",
                project: "tools",
                cpus: 1,
                gib: 1,
                priority: Priority::Low,
                state: JobState::Cancelled,
                pending: None,
                node: None,
                submitted: m(70),
                started: None,
                exit: None,
            }),
            make(Make {
                id: 4,
                name: "train-resnet",
                project: "vision",
                cpus: 6,
                gib: 16,
                priority: Priority::High,
                state: JobState::Running,
                pending: None,
                node: Some("desk"),
                submitted: m(42),
                started: Some(m(41)),
                exit: None,
            }),
            make(Make {
                id: 5,
                name: "eval-checkpoints",
                project: "vision",
                cpus: 2,
                gib: 4,
                priority: Priority::Normal,
                state: JobState::Running,
                pending: None,
                node: Some("build"),
                submitted: m(30),
                started: Some(m(12)),
                exit: None,
            }),
            make(Make {
                id: 6,
                name: "render-figures",
                project: "paper",
                cpus: 4,
                gib: 8,
                priority: Priority::Normal,
                state: JobState::Queued,
                pending: Some(PendingReason::CpuPool),
                node: None,
                submitted: m(9),
                started: None,
                exit: None,
            }),
            make(Make {
                id: 7,
                name: "sweep-lr-0.01",
                project: "vision",
                cpus: 4,
                gib: 24,
                priority: Priority::Low,
                state: JobState::Queued,
                pending: Some(PendingReason::MemoryPool),
                node: None,
                submitted: m(5),
                started: None,
                exit: None,
            }),
            make(Make {
                id: 8,
                name: "nightly-report",
                project: "tools",
                cpus: 1,
                gib: 1,
                priority: Priority::Idle,
                state: JobState::Queued,
                pending: None,
                node: None,
                submitted: m(1),
                started: None,
                exit: None,
            }),
        ];
        let mut logs = BTreeMap::new();
        let mut log = Vec::new();
        for epoch in 1..=24 {
            log.extend_from_slice(
                format!(
                    "epoch {epoch:>2}/60  loss {:.4}  acc {:.3}  {:>4} img/s\n",
                    2.0 / (epoch as f64 + 1.0),
                    0.5 + epoch as f64 * 0.012,
                    410 + epoch * 3
                )
                .as_bytes(),
            );
        }
        // What an untrusted job might print: terminal escapes, a
        // right-to-left override, a bell and an invalid byte.
        log.extend_from_slice(
            b"\x1b[31mwarning\x1b[0m: \xe2\x80\xaeelif.txt \x07\xe2\x80\x8b\xef\xbb\xbf\xff done\n",
        );
        logs.insert((JobId(4), 1), log);
        logs.insert((JobId(5), 1), b"loading checkpoint 3 of 8\n".to_vec());
        logs.insert((JobId(1), 1), b"wrote 1204 files\n".to_vec());
        logs.insert((JobId(2), 1), b"epoch 1/10\nepoch 2/10\nKilled\n".to_vec());
        SampleJobs {
            state: Arc::new(Mutex::new(State {
                nodes: vec![desk, build, gpu, spare],
                jobs,
                logs,
                ..Default::default()
            })),
        }
    }

    /// No nodes and no jobs.
    pub fn empty() -> SampleJobs {
        SampleJobs::default()
    }

    /// Answer as an orchestrator from before summaries, filtered listings,
    /// node capacity and log lengths: listings are whole and bare (the
    /// client filters them, as `JobsClient` does), nodes report no
    /// capacity, reservations or facts, log chunks no length.
    pub fn legacy(self) -> SampleJobs {
        self.lock().legacy = true;
        self
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Every call fails with `e` until cleared.
    pub fn fail(&self, e: Option<ApiError>) {
        self.lock().fail = e;
    }

    /// Every log read fails with `e` until cleared, as when the worker
    /// withholds a secret value.
    pub fn fail_logs(&self, e: Option<ApiError>) {
        self.lock().fail_logs = e;
    }

    /// Access that opens this orchestrator, with a credential saved.
    pub fn access(&self) -> super::Access {
        let api = self.clone();
        super::Access::new(
            move || Ok(Box::new(api.clone()) as Box<dyn JobsApi>),
            || Ok(()),
        )
    }

    /// The first running job.
    pub fn running_job(&self) -> JobId {
        self.lock()
            .jobs
            .iter()
            .find(|d| d.job.state == JobState::Running)
            .map(|d| d.job.id)
            .expect("a running job")
    }

    /// The first queued job.
    pub fn queued_job(&self) -> JobId {
        self.lock()
            .jobs
            .iter()
            .find(|d| d.job.state == JobState::Queued)
            .map(|d| d.job.id)
            .expect("a queued job")
    }

    /// Append `n` older finished jobs.
    pub fn add_finished(&self, n: usize) {
        let mut st = self.lock();
        let now = Utc::now();
        let next = st.jobs.iter().map(|d| d.job.id.0).max().unwrap_or(0) + 1;
        for i in 0..n as u64 {
            let at = now - Duration::days(2) - Duration::minutes(i as i64);
            st.jobs.push(make(Make {
                id: next + i,
                name: "old-run",
                project: "archive",
                cpus: 1,
                gib: 1,
                priority: Priority::Normal,
                state: JobState::Succeeded,
                pending: None,
                node: Some("desk"),
                submitted: at - Duration::minutes(3),
                started: Some(at - Duration::minutes(2)),
                exit: Some((0, false, at)),
            }));
        }
    }

    pub fn append_log(&self, job: JobId, bytes: &[u8]) {
        self.lock()
            .logs
            .entry((job, 1))
            .or_default()
            .extend_from_slice(bytes);
    }

    /// Answer log reads with chunks whose offsets do not add up.
    pub fn corrupt_logs(&self) {
        self.lock().corrupt_logs = true;
    }

    /// How many `get` calls were answered.
    pub fn gets(&self) -> usize {
        self.lock().gets
    }

    /// How many listings (filtered or not) were answered.
    pub fn lists(&self) -> usize {
        self.lock().lists
    }

    /// Log bytes sent so far.
    pub fn log_bytes(&self) -> usize {
        self.lock().log_bytes
    }

    /// Put `lines` lines of earlier output before `job`'s log, so it is
    /// longer than a client keeps and opens at its tail.
    pub fn lengthen_log(&self, job: JobId, lines: usize) {
        let mut st = self.lock();
        let log = st.logs.entry((job, 1)).or_default();
        let mut longer = Vec::new();
        for i in 0..lines {
            longer.extend_from_slice(
                format!("step {i:>6}  warmup  loss {:.4}\n", 4.0 / (i as f64 + 2.0)).as_bytes(),
            );
        }
        longer.append(log);
        *log = longer;
    }

    /// Replace the log of `job`'s first attempt.
    pub fn set_log(&self, job: JobId, bytes: Vec<u8>) {
        self.lock().logs.insert((job, 1), bytes);
    }

    /// The jobs a cancellation was asked for, in order.
    pub fn cancels(&self) -> Vec<JobId> {
        self.lock().cancels.clone()
    }

    fn check(&self) -> ApiResult<MutexGuard<'_, State>> {
        let st = self.lock();
        match &st.fail {
            Some(e) => Err(e.clone()),
            None => Ok(st),
        }
    }
}

/// What a current orchestrator's listing says of a job.
fn summary(d: &JobDetail) -> JobSummary {
    let finished_at = d.job.state.finished().then(|| {
        d.attempts
            .last()
            .and_then(|a| a.exit.as_ref().map(|e| e.finished_at))
            .or_else(|| d.events.last().map(|e| e.at))
            .unwrap_or(d.job.submitted_at)
    });
    JobSummary {
        last_attempt: d.attempts.last().cloned(),
        finished_at,
        cancel_requested: d.job.state == JobState::CancelRequested,
        removal_requested: d.removal_requested,
        resolution_requested: d.resolution_requested,
    }
}

fn unsupported<T>() -> ApiResult<T> {
    Err(ApiError::unavailable(
        "not offered by the sample orchestrator",
    ))
}

impl JobsApi for SampleJobs {
    fn preflight(&self, _: &SubmitJob) -> ApiResult<Option<Job>> {
        unsupported()
    }
    fn put_artifact(&self, _: &ArtifactChunk) -> ApiResult<()> {
        unsupported()
    }
    fn output_manifest(&self, _: AttemptId) -> ApiResult<OutputManifest> {
        unsupported()
    }
    fn read_output(&self, _: AttemptId, _: &OutputQuery) -> ApiResult<OutputChunk> {
        unsupported()
    }
    fn remove(&self, _: JobId) -> ApiResult<()> {
        unsupported()
    }
    fn submit(&self, _: &SubmitJob) -> ApiResult<Job> {
        unsupported()
    }
    fn plan(&self, _: &SubmitJob) -> ApiResult<JobPlan> {
        unsupported()
    }
    fn list(&self) -> ApiResult<Vec<Job>> {
        let mut st = self.check()?;
        st.lists += 1;
        let legacy = st.legacy;
        Ok(st
            .jobs
            .iter()
            .map(|d| {
                let mut job = d.job.clone();
                if !legacy {
                    job.summary = Some(Box::new(summary(d)));
                }
                job
            })
            .collect())
    }
    /// A current orchestrator filters; an older one ignores the query and
    /// the client applies it, so both end the same way here.
    fn list_filtered(&self, filter: &JobListQuery) -> ApiResult<Vec<Job>> {
        Ok(filter.filter(self.list()?))
    }
    fn get(&self, id: JobId) -> ApiResult<JobDetail> {
        let mut st = self.check()?;
        st.gets += 1;
        st.jobs
            .iter()
            .find(|d| d.job.id == id)
            .cloned()
            .ok_or_else(|| ApiError::not_found("no such job"))
    }
    fn cancel(&self, id: JobId) -> ApiResult<Job> {
        let mut st = self.check()?;
        st.cancels.push(id);
        let d = st
            .jobs
            .iter_mut()
            .find(|d| d.job.id == id)
            .ok_or_else(|| ApiError::not_found("no such job"))?;
        let next = match d.job.state {
            JobState::Queued => JobState::Cancelled,
            JobState::Dispatching | JobState::Running | JobState::Uncertain => {
                JobState::CancelRequested
            }
            s => s,
        };
        if next != d.job.state {
            d.job.state = next;
            d.job.pending = None;
            d.events.push(JobEvent {
                loss_evidence: None,
                at: Utc::now(),
                state: next,
                attempt: d.attempts.last().map(|a| a.id),
                reason: None,
            });
        }
        Ok(d.job.clone())
    }
    fn resolve_lost(&self, _: AttemptId) -> ApiResult<Job> {
        unsupported()
    }
    fn force_resolve_lost(&self, _: AttemptId) -> ApiResult<Job> {
        unsupported()
    }
    fn logs(&self, id: JobId, query: &LogQuery) -> ApiResult<LogChunk> {
        let mut st = self.check()?;
        if let Some(e) = &st.fail_logs {
            return Err(e.clone());
        }
        let log = st
            .logs
            .get(&(id, query.attempt))
            .ok_or_else(|| ApiError::not_found("unknown attempt"))?;
        let start = (query.offset as usize).min(log.len());
        let end = (start + query.limit as usize).min(log.len());
        let total = (!st.legacy).then_some(log.len() as u64);
        let bytes = log[start..end].to_vec();
        let len = log.len();
        st.log_bytes += bytes.len();
        Ok(LogChunk {
            total,
            bytes,
            next_offset: if st.corrupt_logs {
                end as u64 + 7
            } else {
                query.offset.max(end as u64)
            },
            eof: end == len,
        })
    }
    fn nodes(&self) -> ApiResult<Vec<JobNode>> {
        let st = self.check()?;
        let mut nodes = st.nodes.clone();
        for n in &mut nodes {
            if st.legacy {
                n.capacity = None;
                n.reserved = None;
                n.probe = None;
                continue;
            }
            if n.capacity.is_none() {
                continue;
            }
            // What the active attempts on this node hold.
            let mut r = Reservation {
                cpus: 0,
                memory: 0,
                devices: Vec::new(),
            };
            for a in st
                .jobs
                .iter()
                .filter(|d| !d.job.state.finished() && d.job.state != JobState::Queued)
                .filter_map(|d| d.attempts.last())
                .filter(|a| a.node == n.name)
            {
                r.cpus += a.reservation.cpus;
                r.memory += a.reservation.memory;
                r.devices.extend(a.reservation.devices.iter().cloned());
            }
            n.reserved = Some(r);
        }
        Ok(nodes)
    }
    fn add_node(&self, _: &JobNodeInput) -> ApiResult<JobNode> {
        unsupported()
    }
    fn remove_node(&self, _: &str) -> ApiResult<()> {
        unsupported()
    }
    fn drain(&self, _: &str) -> ApiResult<JobNode> {
        unsupported()
    }
    fn resume(&self, _: &str) -> ApiResult<JobNode> {
        unsupported()
    }
}
