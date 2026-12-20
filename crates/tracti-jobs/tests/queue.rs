mod common;
use common::*;
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Barrier},
    thread,
};
use tempfile::{TempDir, tempdir};
use tracti_jobs::*;
use tracti_model::{ApiErrorKind, jobs::*};

fn node(name: &str) -> JobNodeInput {
    JobNodeInput {
        name: name.into(),
        ssh: format!("owner@{name}"),
        command: None,
    }
}

fn settings() -> OrchestratorSettings {
    OrchestratorSettings {
        controller_id: "owner".into(),
        max_queued_per_submitter: 32,
        max_running_per_submitter: 8,
        bypass_limit: 1,
        max_launch_refusals: 1,
    }
}

fn open(dir: &TempDir, w: Arc<dyn Worker>, settings: OrchestratorSettings) -> Orchestrator {
    Orchestrator::open(dir.path(), settings, [("node".into(), w)].into(), clock()).unwrap()
}

fn setup() -> (TempDir, Arc<FakeWorker>, Orchestrator) {
    let dir = tempdir().unwrap();
    let w = worker();
    let q = open(&dir, w.clone(), settings());
    q.add_node(&node("node")).unwrap();
    (dir, w, q)
}

fn attempt(id: JobId) -> AttemptId {
    AttemptId { job: id, number: 1 }
}

#[test]
fn same_key_race_across_sqlite_connections_has_one_winner() {
    let dir = tempdir().unwrap();
    let w = worker();
    let start = Arc::new(Barrier::new(4));
    let threads = (0..4)
        .map(|_| {
            let q = open(&dir, w.clone(), settings());
            let start = start.clone();
            thread::spawn(move || {
                start.wait();
                q.submit(&request("key")).unwrap()
            })
        })
        .collect::<Vec<_>>();
    let jobs: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    assert!(jobs.iter().all(|j| j == &jobs[0]));
    let q = open(&dir, w, settings());
    assert_eq!(q.list().unwrap().len(), 1);
    let mut changed = request("key");
    changed.spec.command.push("other".into());
    assert_eq!(
        q.submit(&changed).unwrap_err().kind,
        ApiErrorKind::InvalidArgument
    );
    changed.context.submitter = "other".into();
    assert_ne!(q.submit(&changed).unwrap().id, jobs[0].id);
}

#[test]
fn canonical_inputs_and_plan_do_not_mutate_the_queue() {
    let (_dir, w, q) = setup();
    let mut req = request("key");
    req.spec.source.mode = SourceMode::Worktree;
    req.artifact = Some(SourceArtifact {
        sha256: "a".repeat(64),
        git_commit: "abc".into(),
        dirty: true,
    });
    req.context.tags = vec!["x".into(), "y".into()];
    req.spec.resources.shm = None;
    let plan = q.plan(&req).unwrap();
    assert_eq!(plan.candidates, ["node"]);
    assert!(q.list().unwrap().is_empty());
    assert_eq!(w.starts(), 0);
    let job = q.submit(&req).unwrap();
    req.spec.project = Some(req.context.project.clone());
    req.context.tags.reverse();
    req.spec.tags.push("x".into());
    req.spec.resources.shm = Some(1 << 30);
    assert_eq!(q.submit(&req).unwrap(), job);
    assert_eq!(job.resolved, plan.resolved);
    req.artifact.as_mut().unwrap().sha256 = "b".repeat(64);
    assert!(q.submit(&req).is_err());
}

#[test]
fn lost_after_effect_and_vanished_container_never_dispatch_elsewhere() {
    let dir = tempdir().unwrap();
    let w = worker();
    let other = worker();
    let q = Orchestrator::open(
        dir.path(),
        settings(),
        [
            ("a".into(), w.clone() as Arc<dyn Worker>),
            ("b".into(), other.clone() as Arc<dyn Worker>),
        ]
        .into(),
        clock(),
    )
    .unwrap();
    q.add_node(&node("a")).unwrap();
    q.add_node(&node("b")).unwrap();
    w.next_launch(LaunchFault::LoseAfter);
    let id = q.submit(&request("key")).unwrap().id;
    q.tick().unwrap();
    let row = q.get(id).unwrap();
    assert_eq!(row.attempts[0].state, AttemptState::Uncertain);
    assert_eq!(row.attempts[0].node, "a");
    q.tick().unwrap();
    assert_eq!(q.get(id).unwrap().job.state, JobState::Running);
    w.vanish(attempt(id));
    for _ in 0..3 {
        q.tick().unwrap();
    }
    assert_eq!(q.get(id).unwrap().job.state, JobState::Uncertain);
    assert_eq!(w.starts(), 1);
    assert_eq!(other.starts(), 0);
    assert!(q.remove_node("a").is_err());
    assert_eq!(q.cancel(id).unwrap().state, JobState::CancelRequested);
}

#[test]
fn lost_before_effect_and_late_arrival_are_fenced_by_stop() {
    for fault in [LaunchFault::LoseBefore, LaunchFault::Delay] {
        let (dir, w, q) = setup();
        w.next_launch(fault);
        let id = q.submit(&request("key")).unwrap().id;
        q.tick().unwrap();
        drop(q);
        let q = open(&dir, w.clone(), settings());
        q.tick().unwrap();
        assert_eq!(q.get(id).unwrap().job.state, JobState::Uncertain);
        assert_eq!(q.cancel(id).unwrap().state, JobState::Cancelled);
        if matches!(fault, LaunchFault::Delay) {
            assert!(matches!(w.deliver_delayed(), Some(AgentReply::Refused(_))));
        }
        q.tick().unwrap();
        assert_eq!(w.starts(), 0);
    }
}

#[test]
fn cancel_retries_after_restart_and_keeps_capacity_until_confirmed() {
    let (dir, w, q) = setup();
    let mut req = request("full");
    req.spec.resources.cpus = 4;
    let id = q.submit(&req).unwrap().id;
    q.tick().unwrap();
    w.lose_next_stop_reply();
    assert_eq!(q.cancel(id).unwrap().state, JobState::CancelRequested);
    assert_eq!(
        q.get(id).unwrap().attempts[0].state,
        AttemptState::Uncertain
    );
    assert!(q.remove_node("node").is_err());
    assert_eq!(
        q.plan(&request("next")).unwrap().pending,
        Some(PendingReason::InventoryConflict)
    );
    drop(q);
    let q = open(&dir, w.clone(), settings());
    let second = q.submit(&request("next")).unwrap().id;
    q.tick().unwrap();
    assert_eq!(q.get(second).unwrap().job.state, JobState::Running);
    assert_eq!(
        q.get(id).unwrap().attempts[0].state,
        AttemptState::Cancelled
    );
    assert_eq!(w.starts(), 2);
}

#[test]
fn fast_exit_retained_and_bounded_logs_never_enter_sqlite() {
    let (dir, w, q) = setup();
    let mut req = request("key");
    let yaml = "name: demo\nimage: img\nsource: {mode: none}\ncommand: [test]\nresources: {cpus: 1, memory: 4GiB}\n";
    let sentinel = "private-test-value";
    let parse_error = parse_yaml(&format!("{yaml}env: {{HF_TOKEN: {sentinel}}}")).unwrap_err();
    assert!(parse_error.message.contains("HF_TOKEN"));
    // A submitter can add a secret reference after parsing a public
    // parameter. Submission must revalidate before serializing anything.
    req.spec = parse_yaml(&format!("{yaml}env: {{CUSTOM: {sentinel}}}")).unwrap();
    req.spec
        .secrets
        .push(SecretName::try_from("CUSTOM".to_string()).unwrap());
    let submit_error = q.submit(&req).unwrap_err();
    assert_eq!(submit_error.kind, ApiErrorKind::InvalidArgument);
    assert!(q.list().unwrap().is_empty());
    req.spec = parse_yaml(&format!("{yaml}secrets: [HF_TOKEN]")).unwrap();
    w.next_launch(LaunchFault::FastExit(7));
    let id = q.submit(&req).unwrap().id;
    q.tick().unwrap();
    w.set_logs(attempt(id), b"hello-log-sentinel".to_vec());
    let mut query = LogQuery {
        attempt: 1,
        offset: 0,
        limit: 5,
    };
    let chunk = q.logs(id, &query).unwrap();
    assert_eq!(chunk.bytes, b"hello");
    assert_eq!(chunk.next_offset, 5);
    assert!(!chunk.eof);
    query.limit = MAX_CHUNK_BYTES + 1;
    assert!(q.logs(id, &query).is_err());
    q.tick().unwrap();
    let detail = q.get(id).unwrap();
    assert_eq!(detail.job.state, JobState::Failed);
    assert_eq!(detail.attempts[0].exit.as_ref().unwrap().code, 7);
    assert_eq!(w.starts(), 1);
    let output =
        serde_json::to_string(&(parse_error, submit_error, req, detail, q.list().unwrap()))
            .unwrap();
    drop(q);
    let db = std::fs::read(dir.path().join("jobs.db")).unwrap();
    for value in [sentinel, "hello-log-sentinel"] {
        assert!(!output.contains(value));
        assert!(!db.windows(value.len()).any(|b| b == value.as_bytes()));
    }
}

#[test]
fn sleeping_node_drains_and_recovers() {
    let (_dir, w, q) = setup();
    w.set_online(false);
    let id = q.submit(&request("key")).unwrap().id;
    q.tick().unwrap();
    assert_eq!(
        q.get(id).unwrap().job.pending,
        Some(PendingReason::Unreachable)
    );
    w.set_online(true);
    q.drain("node").unwrap();
    q.tick().unwrap();
    assert_eq!(
        q.get(id).unwrap().job.pending,
        Some(PendingReason::Draining)
    );
    q.resume("node").unwrap();
    q.tick().unwrap();
    w.set_online(false);
    q.tick().unwrap();
    assert_eq!(q.get(id).unwrap().job.state, JobState::Uncertain);
    w.finish(attempt(id), 0);
    w.set_online(true);
    q.tick().unwrap();
    assert_eq!(q.get(id).unwrap().job.state, JobState::Succeeded);
    q.remove_node("node").unwrap();
    assert!(q.nodes().unwrap().is_empty());
}

#[test]
fn controller_change_needs_explicit_transfer() {
    let (dir, w, q) = setup();
    q.remove_node("node").unwrap();
    let other = OrchestratorSettings {
        controller_id: "other".into(),
        ..settings()
    };
    assert!(Orchestrator::open(dir.path(), other.clone(), Default::default(), clock()).is_err());
    let tmp = tempdir().unwrap();
    let other_q = open(&tmp, w, other);
    assert_eq!(
        other_q.add_node(&node("node")).unwrap_err().kind,
        ApiErrorKind::Forbidden
    );
}

// Pause the controller at the actual call boundary, outside the fake's lock.
struct Paused {
    w: Arc<FakeWorker>,
    ready: Barrier,
    resume: Barrier,
    after: bool,
}

impl Worker for Paused {
    fn call(&self, request: AgentRequest) -> Result<AgentResponse, TransportError> {
        if !matches!(request.command, AgentCommand::Launch(_)) {
            return self.w.call(request);
        }
        let result = self.after.then(|| self.w.call(request.clone()));
        self.ready.wait();
        self.resume.wait();
        result.unwrap_or_else(|| self.w.call(request))
    }
}

#[test]
fn cancel_during_launch_wins_on_either_side_of_the_worker_lock() {
    for after in [false, true] {
        let dir = tempdir().unwrap();
        let gate = Arc::new(Paused {
            w: worker(),
            ready: Barrier::new(2),
            resume: Barrier::new(2),
            after,
        });
        let q = Arc::new(open(&dir, gate.clone(), settings()));
        q.add_node(&node("node")).unwrap();
        let id = q.submit(&request("key")).unwrap().id;
        let ticking = q.clone();
        let handle = thread::spawn(move || ticking.tick().unwrap());
        gate.ready.wait();
        let saved = q.get(id).unwrap();
        assert_eq!(saved.job.state, JobState::Dispatching);
        assert_eq!(saved.attempts[0].reservation.memory, 4 << 30);
        assert_eq!(q.cancel(id).unwrap().state, JobState::Cancelled);
        gate.resume.wait();
        handle.join().unwrap();
        q.tick().unwrap();
        assert_eq!(q.get(id).unwrap().job.state, JobState::Cancelled);
        assert_eq!(gate.w.starts(), usize::from(after));
    }
}

struct Crash {
    w: Arc<FakeWorker>,
    after: bool,
}

impl Worker for Crash {
    fn call(&self, req: AgentRequest) -> Result<AgentResponse, TransportError> {
        if matches!(req.command, AgentCommand::Launch(_)) {
            if self.after {
                self.w.call(req).unwrap();
            }
            panic!("simulated restart");
        }
        self.w.call(req)
    }
}

#[test]
fn reopen_before_reservation_before_and_after_effect_and_after_ack() {
    for after in [false, true] {
        let (dir, w, q) = setup();
        let id = q.submit(&request("key")).unwrap().id;
        drop(q);
        let q = open(
            &dir,
            Arc::new(Crash {
                w: w.clone(),
                after,
            }),
            settings(),
        );
        assert!(catch_unwind(AssertUnwindSafe(|| q.tick())).is_err());
        drop(q);
        let q = open(&dir, w.clone(), settings());
        assert_eq!(q.get(id).unwrap().job.state, JobState::Dispatching);
        q.tick().unwrap();
        let row = q.get(id).unwrap();
        assert_eq!(
            row.job.state,
            if after {
                JobState::Running
            } else {
                JobState::Uncertain
            }
        );
        assert_eq!(row.attempts.len(), 1);
        assert_eq!(row.attempts[0].id.container_name(), "tracti-1-a1");
        assert_eq!(row.events.len(), 3);
        assert_eq!(w.starts(), usize::from(after));
    }
    let (dir, w, q) = setup();
    let id = q.submit(&request("ack")).unwrap().id;
    q.tick().unwrap();
    drop(q);
    w.finish(attempt(id), 0);
    let q = open(&dir, w.clone(), settings());
    q.tick().unwrap();
    drop(q);
    let q = open(&dir, w.clone(), settings());
    q.tick().unwrap();
    assert_eq!(q.get(id).unwrap().job.state, JobState::Succeeded);
    assert_eq!(w.starts(), 1);
}

#[test]
fn class_rotation_and_fifo_survive_reopen() {
    let (dir, w, q) = setup();
    let submit = |key, project: &str, priority| {
        let mut req = request(key);
        req.spec.priority = priority;
        req.spec.project = Some(project.into());
        req.spec.resources.cpus = 4;
        q.submit(&req).unwrap().id
    };
    let low = submit("low", "a", Priority::Low);
    let a1 = submit("a1", "a", Priority::Normal);
    let a2 = submit("a2", "a", Priority::Normal);
    let b1 = submit("b1", "b", Priority::Normal);
    let high = submit("high", "b", Priority::High);
    drop(q);
    for expected in [high, a1, b1, a2, low] {
        let q = open(&dir, w.clone(), settings());
        q.tick().unwrap();
        let jobs = q.list().unwrap();
        assert_eq!(
            jobs.iter()
                .filter(|j| j.state == JobState::Running)
                .map(|j| j.id)
                .collect::<Vec<_>>(),
            [expected]
        );
        assert!(
            jobs.iter()
                .all(|j| (j.state == JobState::Queued) == j.pending.is_some())
        );
        w.finish(attempt(expected), 0);
    }
}

#[test]
fn protect_a_feasible_large_job_after_one_bypass() {
    let (dir, w, q) = setup();
    let mut huge = request("impossible");
    huge.spec.resources.cpus = 5;
    let impossible = q.submit(&huge).unwrap().id;
    let a = q.submit(&request("a")).unwrap().id;
    let mut big = request("big");
    big.spec.resources.cpus = 4;
    let b = q.submit(&big).unwrap().id;
    let c = q.submit(&request("c")).unwrap().id;
    let d = q.submit(&request("d")).unwrap().id;
    q.tick().unwrap();
    assert_eq!(q.get(impossible).unwrap().job.bypasses, 0);
    assert_eq!(q.get(b).unwrap().job.bypasses, 1);
    assert_eq!(q.get(c).unwrap().job.state, JobState::Running);
    assert_eq!(
        q.get(d).unwrap().job.pending,
        Some(PendingReason::BypassLimit)
    );
    drop(q);
    let q = open(&dir, w.clone(), settings());
    w.finish(attempt(a), 0);
    q.tick().unwrap();
    assert_eq!(
        q.get(d).unwrap().job.pending,
        Some(PendingReason::BypassLimit)
    );
    w.finish(attempt(c), 0);
    q.tick().unwrap();
    assert_eq!(q.get(b).unwrap().job.state, JobState::Running);
}

#[test]
fn queued_and_running_caps_span_projects_and_uncertainty() {
    let dir = tempdir().unwrap();
    let w = worker();
    let q = open(
        &dir,
        w.clone(),
        OrchestratorSettings {
            max_queued_per_submitter: 2,
            max_running_per_submitter: 1,
            ..settings()
        },
    );
    q.add_node(&node("node")).unwrap();
    let a = q.submit(&request("a")).unwrap().id;
    let mut second = request("b");
    second.spec.project = Some("beta".into());
    let b = q.submit(&second).unwrap().id;
    assert_eq!(q.submit(&request("a")).unwrap().id, a);
    assert!(q.submit(&request("c")).is_err());
    let mut third = request("c");
    third.context.submitter = "another".into();
    let c = q.submit(&third).unwrap().id;
    w.next_launch(LaunchFault::LoseAfter);
    q.tick().unwrap();
    assert_eq!(w.starts(), 1);
    assert_eq!(q.get(a).unwrap().job.state, JobState::Uncertain);
    assert_eq!(
        q.get(b).unwrap().job.pending,
        Some(PendingReason::SubmitterLimit)
    );
    assert_eq!(q.get(c).unwrap().attempts[0].state, AttemptState::NotSent);
    q.tick().unwrap();
    assert_eq!(q.get(c).unwrap().job.state, JobState::Running);
    assert_eq!(q.cancel(b).unwrap().state, JobState::Cancelled);
    assert!(q.get(b).unwrap().attempts.is_empty());
}

#[test]
fn policy_visibility_and_worker_authority() {
    let (_dir, w, q) = setup();
    let mut denied = request("bad");
    denied.spec.image = "unlisted".into();
    let bad = q.submit(&denied).unwrap().id;
    q.tick().unwrap();
    assert_eq!(q.get(bad).unwrap().job.pending, Some(PendingReason::Policy));
    w.set_evidence(AdmissionEvidence {
        free_memory: 18 << 30,
        pressured: true,
        devices: vec![],
    });
    let id = q.submit(&request("valid")).unwrap().id;
    q.tick().unwrap();
    assert_eq!(
        q.nodes().unwrap()[0].blocked,
        Some(PendingReason::Pressured)
    );
    assert_eq!(
        q.get(id).unwrap().job.pending,
        Some(PendingReason::Pressured)
    );
    assert_eq!(w.starts(), 0);
}

#[test]
fn created_is_not_proof_of_start_after_restart() {
    let (dir, w, q) = setup();
    w.next_launch(LaunchFault::LoseAfterCreate);
    let id = q.submit(&request("created")).unwrap().id;
    q.tick().unwrap();
    drop(q);
    let q = open(&dir, w.clone(), settings());
    q.tick().unwrap();
    let detail = q.get(id).unwrap();
    assert_eq!(detail.job.state, JobState::Uncertain);
    assert_eq!(detail.attempts[0].started_at, None);
    assert_eq!(
        q.plan(&request("next")).unwrap().pending,
        Some(PendingReason::InventoryConflict)
    );
    assert_eq!(w.starts(), 0);
    assert_eq!(q.cancel(id).unwrap().state, JobState::Cancelled);
    q.tick().unwrap();
    assert_eq!(q.nodes().unwrap()[0].blocked, None);
}

// No sleeps or scheduler timing assumptions. Pause exactly after the worker's
// snapshot, letting cancellation commit before reconciliation.
struct Snapshot {
    w: Arc<FakeWorker>,
    armed: std::sync::atomic::AtomicBool,
    ready: Barrier,
    resume: Barrier,
}

impl Worker for Snapshot {
    fn call(&self, request: AgentRequest) -> Result<AgentResponse, TransportError> {
        let inspect = matches!(request.command, AgentCommand::Inspect);
        let result = self.w.call(request);
        if inspect && self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.ready.wait();
            self.resume.wait();
        }
        result
    }
}

#[test]
fn cancelled_after_inspection_does_not_poison_healthy_jobs() {
    let dir = tempdir().unwrap();
    let gate = Arc::new(Snapshot {
        w: worker(),
        armed: false.into(),
        ready: Barrier::new(2),
        resume: Barrier::new(2),
    });
    let q = Arc::new(open(&dir, gate.clone(), settings()));
    q.add_node(&node("node")).unwrap();
    let a = q.submit(&request("a")).unwrap().id;
    let b = q.submit(&request("b")).unwrap().id;
    q.tick().unwrap();
    gate.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let ticking = q.clone();
    let handle = thread::spawn(move || ticking.tick().unwrap());
    gate.ready.wait();
    assert_eq!(q.cancel(a).unwrap().state, JobState::Cancelled);
    gate.resume.wait();
    handle.join().unwrap();
    assert_eq!(q.nodes().unwrap()[0].blocked, None);
    let detail = q.get(b).unwrap();
    assert_eq!(detail.job.state, JobState::Running);
    assert!(!detail.events.iter().any(|e| e.state == JobState::Uncertain));
}

#[test]
fn failed_cancel_of_vanished_container_blocks_plan_and_tick() {
    let (_dir, w, q) = setup();
    let a = q.submit(&request("a")).unwrap().id;
    q.tick().unwrap();
    w.vanish(attempt(a));
    q.tick().unwrap();
    assert_eq!(q.cancel(a).unwrap().state, JobState::CancelRequested);
    let b = q.submit(&request("b")).unwrap().id;
    let blocked = Some(PendingReason::InventoryConflict);
    assert_eq!(q.plan(&request("b")).unwrap().pending, blocked);
    q.tick().unwrap();
    assert_eq!(q.get(b).unwrap().job.pending, blocked);
    assert_eq!(q.nodes().unwrap()[0].blocked, blocked);
    assert_eq!(q.drain("node").unwrap().blocked, blocked);
    assert_eq!(q.resume("node").unwrap().blocked, blocked);
    assert_eq!(q.add_node(&node("node")).unwrap().blocked, blocked);
    q.resolve_lost(attempt(a)).unwrap();
    assert_eq!(q.nodes().unwrap()[0].blocked, None);
    assert_eq!(w.starts(), 1);
}

#[test]
fn simultaneous_tick_is_rejected_but_api_remains_available() {
    let dir = tempdir().unwrap();
    let gate = Arc::new(Paused {
        w: worker(),
        ready: Barrier::new(2),
        resume: Barrier::new(2),
        after: false,
    });
    let q = Arc::new(open(&dir, gate.clone(), settings()));
    q.add_node(&node("node")).unwrap();
    let id = q.submit(&request("key")).unwrap().id;
    let ticking = q.clone();
    let handle = thread::spawn(move || ticking.tick().unwrap());
    gate.ready.wait();
    let second = q.tick();
    let observed = q.get(id).unwrap();
    gate.resume.wait();
    handle.join().unwrap();
    assert_eq!(second.unwrap_err().kind, ApiErrorKind::Unavailable);
    assert_eq!(observed.job.state, JobState::Dispatching);
    assert_eq!(q.get(id).unwrap().job.state, JobState::Running);
}

#[test]
fn queue_uses_wal() {
    let (dir, _w, _q) = setup();
    let db = rusqlite::Connection::open(dir.path().join("jobs.db")).unwrap();
    assert_eq!(
        db.query_one("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "wal"
    );
}

#[test]
fn no_zero_bypass_limit() {
    let dir = tempdir().unwrap();
    assert!(
        Orchestrator::open(
            dir.path(),
            OrchestratorSettings {
                bypass_limit: 0,
                ..settings()
            },
            Default::default(),
            clock()
        )
        .is_err()
    );
}

#[test]
fn invalid_worker_frames_are_protocol_errors() {
    struct Bad {
        w: Arc<FakeWorker>,
        enroll: bool,
    }
    impl Worker for Bad {
        fn call(&self, req: AgentRequest) -> Result<AgentResponse, TransportError> {
            match req.command {
                AgentCommand::Hello | AgentCommand::Enroll if self.enroll => self.w.call(req),
                _ => Err(TransportError::InvalidFrame),
            }
        }
    }
    let dir = tempdir().unwrap();
    let q = open(
        &dir,
        Arc::new(Bad {
            w: worker(),
            enroll: false,
        }),
        settings(),
    );
    assert!(
        q.add_node(&node("node"))
            .unwrap_err()
            .message
            .contains("protocol")
    );
    drop(q);
    let q = open(
        &dir,
        Arc::new(Bad {
            w: worker(),
            enroll: true,
        }),
        settings(),
    );
    q.add_node(&node("node")).unwrap();
    q.tick().unwrap();
    assert_eq!(
        q.nodes().unwrap()[0].blocked,
        Some(PendingReason::ProtocolMismatch)
    );
}

fn gpu_evidence(free: u64) -> AdmissionEvidence {
    AdmissionEvidence {
        free_memory: 18 << 30,
        pressured: false,
        devices: ["GPU-A", "GPU-B"]
            .map(|uuid| GpuEvidence {
                uuid: uuid.into(),
                nvidia_runtime: Some(true),
                outside_cuda: Some(false),
                total_vram: Some(24 << 30),
                free_vram: Some(free),
            })
            .to_vec(),
    }
}

fn gpu_worker() -> Arc<FakeWorker> {
    Arc::new(FakeWorker::new(
        WorkerPolicy {
            enabled: true,
            pool: ResourcePool {
                cpus: 4,
                memory: 16 << 30,
            },
            allowed_images: ["img".into()].into(),
            gpu_devices: ["GPU-A".into(), "GPU-B".into()].into(),
            ..Default::default()
        },
        gpu_evidence(24 << 30),
        clock(),
    ))
}

fn gpu_request(key: &str, count: u32) -> SubmitJob {
    let mut req = request(key);
    req.spec.resources.gpus = count;
    req
}

#[test]
fn freeing_a_held_device_after_inspection_does_not_move_the_reservation() {
    let dir = tempdir().unwrap();
    let w = gpu_worker();
    let gate = Arc::new(Snapshot {
        w: w.clone(),
        armed: false.into(),
        ready: Barrier::new(2),
        resume: Barrier::new(2),
    });
    let q = Arc::new(open(&dir, gate.clone(), settings()));
    q.add_node(&node("node")).unwrap();
    let a = q.submit(&gpu_request("a", 1)).unwrap().id;
    q.tick().unwrap();
    assert_eq!(q.get(a).unwrap().attempts[0].reservation.devices, ["GPU-A"]);
    let b = q.submit(&gpu_request("b", 1)).unwrap().id;
    gate.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let ticking = q.clone();
    let task = thread::spawn(move || ticking.tick().unwrap());
    gate.ready.wait();
    w.finish(attempt(a), 0);
    gate.resume.wait();
    task.join().unwrap();
    let detail = q.get(b).unwrap();
    assert_eq!(detail.attempts[0].reservation.devices, ["GPU-B"]);
    assert_eq!(detail.job.state, JobState::Running);
    assert_eq!(w.starts(), 2);
}

#[test]
fn capacity_beats_later_draining_or_offline_node() {
    let dir = tempdir().unwrap();
    let a = gpu_worker();
    let z = worker();
    let q = Orchestrator::open(
        dir.path(),
        settings(),
        [
            ("a".into(), a.clone() as Arc<dyn Worker>),
            ("z".into(), z.clone() as Arc<dyn Worker>),
        ]
        .into(),
        clock(),
    )
    .unwrap();
    q.add_node(&node("a")).unwrap();
    q.add_node(&node("z")).unwrap();
    q.drain("z").unwrap();
    q.submit(&gpu_request("a", 2)).unwrap();
    q.tick().unwrap();
    let next = gpu_request("b", 1);
    assert_eq!(q.plan(&next).unwrap().pending, Some(PendingReason::GpuBusy));
    q.resume("z").unwrap();
    z.set_online(false);
    let id = q.submit(&next).unwrap().id;
    q.tick().unwrap();
    assert_eq!(q.get(id).unwrap().job.pending, Some(PendingReason::GpuBusy));
}

#[test]
fn minimum_vram_is_recoverable_when_holders_finish() {
    let dir = tempdir().unwrap();
    let w = gpu_worker();
    let q = open(&dir, w.clone(), settings());
    q.add_node(&node("node")).unwrap();
    let holder = q.submit(&gpu_request("holder", 2)).unwrap().id;
    q.tick().unwrap();
    w.set_evidence(gpu_evidence(4 << 30));
    let mut big = gpu_request("large", 2);
    big.spec.resources.min_free_vram = 16 << 30;
    let waiting = q.submit(&big).unwrap().id;
    q.submit(&request("bypass")).unwrap();
    let small = q.submit(&request("small")).unwrap().id;
    q.tick().unwrap();
    assert_eq!(q.get(waiting).unwrap().job.bypasses, 1);
    assert_eq!(
        q.get(small).unwrap().job.pending,
        Some(PendingReason::BypassLimit)
    );
    w.finish(attempt(holder), 0);
    w.set_evidence(gpu_evidence(24 << 30));
    q.tick().unwrap();
    assert_eq!(q.get(waiting).unwrap().job.state, JobState::Running);
}

// Force a change after planning but before the fake's real worker-side check.
struct Pressure(Arc<FakeWorker>);
impl Worker for Pressure {
    fn call(&self, req: AgentRequest) -> Result<AgentResponse, TransportError> {
        if matches!(req.command, AgentCommand::Launch(_)) {
            self.0.set_evidence(AdmissionEvidence {
                free_memory: 0,
                pressured: true,
                devices: vec![],
            });
        }
        self.0.call(req)
    }
}

#[test]
fn fenced_capacity_refusal_keeps_history_across_restart() {
    let dir = tempdir().unwrap();
    let w = worker();
    let q = open(&dir, Arc::new(Pressure(w.clone())), settings());
    q.add_node(&node("node")).unwrap();
    let id = q.submit(&request("a")).unwrap().id;
    q.tick().unwrap();
    let first = q.get(id).unwrap();
    assert_eq!(first.job.state, JobState::Queued);
    assert_eq!(first.job.pending, Some(PendingReason::Pressured));
    assert_eq!(first.attempts[0].state, AttemptState::Failed);
    assert_eq!(w.starts(), 0);
    drop(q);
    w.set_evidence(gpu_evidence(0));
    let q = open(&dir, w.clone(), settings());
    q.tick().unwrap();
    let detail = q.get(id).unwrap();
    assert_eq!(detail.job.state, JobState::Running);
    assert_eq!(detail.attempts.len(), 2);
    assert_eq!(detail.attempts[0], first.attempts[0]);
    assert_eq!(detail.attempts[1].id.number, 2);
    w.set_logs(detail.attempts[1].id, b"second".to_vec());
    let mut query = LogQuery {
        attempt: 1,
        offset: 0,
        limit: 6,
    };
    assert_eq!(q.logs(id, &query).unwrap_err().kind, ApiErrorKind::NotFound);
    query.attempt = 2;
    assert_eq!(q.logs(id, &query).unwrap().bytes, b"second");
    assert_eq!(
        detail.events.last().unwrap().attempt,
        Some(detail.attempts[1].id)
    );
    assert_eq!(w.starts(), 1);
}

#[test]
fn worker_checks_each_reserved_uuid_and_enforces_exclusivity() {
    let w = gpu_worker();
    let call = |command| {
        w.call(AgentRequest {
            protocol: JOBS_AGENT_PROTOCOL,
            controller_id: "owner".into(),
            request_id: 1,
            worker_id: Some(w.worker_id()),
            command,
        })
        .unwrap()
        .reply
    };
    call(AgentCommand::Enroll);
    let launch = |id, devices: Vec<String>| {
        let req = gpu_request("gpu", devices.len() as u32);
        call(AgentCommand::Launch(Box::new(Launch {
            attempt: attempt(JobId(id)),
            resolved: resolve(&req).unwrap(),
            reservation: Reservation {
                cpus: 1,
                memory: 4 << 30,
                devices,
            },
        })))
    };
    let policy = AgentReply::Refused(PendingReason::Policy);
    assert_eq!(launch(1, vec!["GPU-X".into()]), policy);
    assert_eq!(launch(2, vec!["GPU-B".into(), "GPU-B".into()]), policy);
    let mut evidence = gpu_evidence(16 << 30);
    evidence.devices[1].outside_cuda = None;
    w.set_evidence(evidence);
    assert_eq!(
        launch(3, vec!["GPU-B".into()]),
        AgentReply::Refused(PendingReason::GpuEvidence)
    );
    w.set_evidence(gpu_evidence(16 << 30));
    assert!(matches!(
        launch(4, vec!["GPU-B".into(), "GPU-A".into()]),
        AgentReply::Launched { .. }
    ));
    assert_eq!(
        launch(5, vec!["GPU-A".into()]),
        AgentReply::Refused(PendingReason::GpuBusy)
    );
    assert_eq!(w.starts(), 1);
}

#[test]
fn only_owner_resolution_of_current_uncertainty_releases_a_missing_attempt() {
    for cancel in [false, true] {
        let (dir, w, q) = setup();
        let id = q.submit(&request("missing")).unwrap().id;
        assert!(q.resolve_lost(attempt(id)).is_err());
        q.tick().unwrap();
        assert!(q.resolve_lost(attempt(id)).is_err());
        w.vanish(attempt(id));
        q.tick().unwrap();
        if cancel {
            q.cancel(id).unwrap();
        }
        assert!(q.resolve_lost(AttemptId { job: id, number: 2 }).is_err());
        assert_eq!(
            q.resolve_lost(attempt(id)).unwrap().state,
            JobState::ManuallyLost
        );
        assert!(q.resolve_lost(attempt(id)).is_err());
        assert_eq!(q.nodes().unwrap()[0].blocked, None);
        drop(q);
        let q = open(&dir, w.clone(), settings());
        let detail = q.get(id).unwrap();
        assert_eq!(detail.events.last().unwrap().state, JobState::ManuallyLost);
        assert_eq!(detail.attempts[0].state, AttemptState::ManuallyLost);
        let next = q.submit(&request("other")).unwrap().id;
        q.tick().unwrap();
        assert_eq!(q.get(next).unwrap().job.state, JobState::Running);
        assert_eq!(q.get(id).unwrap().attempts.len(), 1);
        q.cancel(next).unwrap();
        q.remove_node("node").unwrap();
    }
}

#[test]
fn fenced_refusals_stop_at_the_bound_without_a_start() {
    for limit in [0, 1, 2] {
        let dir = tempdir().unwrap();
        let w = worker();
        let q = open(
            &dir,
            Arc::new(Pressure(w.clone())),
            OrchestratorSettings {
                max_launch_refusals: limit,
                ..settings()
            },
        );
        q.add_node(&node("node")).unwrap();
        let id = q.submit(&request("a")).unwrap().id;
        for _ in 0..limit + 2 {
            w.set_evidence(gpu_evidence(0));
            q.tick().unwrap();
        }
        let detail = q.get(id).unwrap();
        assert_eq!(detail.job.state, JobState::Failed);
        assert_eq!(detail.attempts.len(), limit as usize + 1);
        for (i, a) in detail.attempts.iter().enumerate() {
            assert_eq!(a.id.number, i as u32 + 1);
            assert_eq!(a.refusal, Some(PendingReason::Pressured));
            assert_eq!(a.state, AttemptState::Failed);
        }
        assert_eq!(
            detail.events.last().unwrap().reason,
            Some(PendingReason::Pressured)
        );
        assert_eq!(w.starts(), 0);
        q.remove_node("node").unwrap();
    }
}

#[test]
fn policy_refusal_at_launch_is_terminal() {
    // The controller's stale capability snapshot allows an image the
    // actual worker policy refuses under its lock.
    struct Stale(Arc<FakeWorker>);
    impl Worker for Stale {
        fn call(&self, req: AgentRequest) -> Result<AgentResponse, TransportError> {
            let mut response = self.0.call(req)?;
            if let AgentReply::Inventory(inv) = &mut response.reply {
                inv.capabilities.allowed_images.insert("old".into());
            }
            Ok(response)
        }
    }
    let dir = tempdir().unwrap();
    let w = worker();
    let q = open(&dir, Arc::new(Stale(w.clone())), settings());
    q.add_node(&node("node")).unwrap();
    let mut req = request("stale");
    req.spec.image = "old".into();
    let id = q.submit(&req).unwrap().id;
    q.tick().unwrap();
    q.tick().unwrap();
    let detail = q.get(id).unwrap();
    assert_eq!(detail.job.state, JobState::Failed);
    assert_eq!(detail.attempts.len(), 1);
    assert_eq!(detail.attempts[0].refusal, Some(PendingReason::Policy));
    assert_eq!(w.starts(), 0);
}

#[test]
fn node_address_and_command_survive_reopen() {
    let dir = tempdir().unwrap();
    let w = worker();
    let q = open(&dir, w.clone(), settings());
    let mut input = node("node");
    input.command = Some("custom-tracti".into());
    let added = q.add_node(&input).unwrap();
    assert_eq!(added.ssh, "owner@node");
    assert_eq!(added.command, input.command);
    drop(q);
    let q = open(&dir, w, settings());
    assert_eq!(q.nodes().unwrap(), std::slice::from_ref(&added));
    assert_eq!(q.add_node(&input).unwrap(), added);
    for bad in ["", "-x", "a b", "new@elsewhere"] {
        input.ssh = bad.into();
        assert_eq!(
            q.add_node(&input).unwrap_err().kind,
            ApiErrorKind::InvalidArgument
        );
    }
    assert_eq!(q.nodes().unwrap(), [added]);
}

#[test]
fn a_node_added_during_inspection_awaits_the_next_tick() {
    let dir = tempdir().unwrap();
    let gate = Arc::new(Snapshot {
        w: worker(),
        armed: true.into(),
        ready: Barrier::new(2),
        resume: Barrier::new(2),
    });
    let q = Arc::new(
        Orchestrator::open(
            dir.path(),
            settings(),
            [
                ("a".into(), gate.clone() as Arc<dyn Worker>),
                ("b".into(), worker() as Arc<dyn Worker>),
            ]
            .into(),
            clock(),
        )
        .unwrap(),
    );
    q.add_node(&node("a")).unwrap();
    let mut req = request("later");
    req.spec.placement.nodes = vec!["b".into()];
    let id = q.submit(&req).unwrap().id;
    let ticking = q.clone();
    let handle = thread::spawn(move || ticking.tick().unwrap());
    gate.ready.wait();
    q.add_node(&node("b")).unwrap();
    gate.resume.wait();
    handle.join().unwrap();
    assert_eq!(
        q.get(id).unwrap().job.pending,
        Some(PendingReason::AwaitingTick)
    );
    q.tick().unwrap();
    assert_eq!(q.get(id).unwrap().job.state, JobState::Running);
}

#[test]
fn resolution_fences_late_and_live_launches_before_release() {
    for fault in [LaunchFault::Delay, LaunchFault::LoseAfter] {
        let (_dir, w, q) = setup();
        w.next_launch(fault);
        let id = q.submit(&request("lost")).unwrap().id;
        q.tick().unwrap();
        let a = attempt(id);
        q.resolve_lost(a).unwrap();
        if matches!(fault, LaunchFault::Delay) {
            assert!(matches!(w.deliver_delayed(), Some(AgentReply::Refused(_))));
            assert_eq!(w.starts(), 0);
        } else {
            assert!(q.get(id).unwrap().attempts[0].exit.is_some());
        }
        q.tick().unwrap();
        assert_eq!(q.nodes().unwrap()[0].blocked, None);
    }
}

#[test]
fn resolution_requires_an_acknowledgement() {
    let (_dir, w, q) = setup();
    w.next_launch(LaunchFault::LoseAfter);
    let id = q.submit(&request("lost")).unwrap().id;
    q.tick().unwrap();
    w.set_online(false);
    assert!(q.resolve_lost(attempt(id)).is_err());
    w.set_online(true);
    w.lose_next_stop_reply();
    assert!(q.resolve_lost(attempt(id)).is_err());
    assert_eq!(q.get(id).unwrap().job.state, JobState::Uncertain);
    assert!(q.remove_node("node").is_err());
    q.resolve_lost(attempt(id)).unwrap();
}

#[test]
fn uncertainty_skips_the_rest_of_this_node_only() {
    let dir = tempdir().unwrap();
    let a = worker();
    let b = worker();
    let q = Orchestrator::open(
        dir.path(),
        settings(),
        [
            ("a".into(), a.clone() as Arc<dyn Worker>),
            ("b".into(), b.clone() as Arc<dyn Worker>),
        ]
        .into(),
        clock(),
    )
    .unwrap();
    for n in ["a", "b"] {
        q.add_node(&node(n)).unwrap();
    }
    a.next_launch(LaunchFault::Delay);
    let id = q.submit(&request("one")).unwrap().id;
    let skipped = q.submit(&request("two")).unwrap().id;
    let mut other = request("other");
    other.spec.placement.nodes = vec!["b".into()];
    q.submit(&other).unwrap();
    q.tick().unwrap();
    assert_eq!(a.starts(), 0);
    assert_eq!(b.starts(), 1);
    let detail = q.get(skipped).unwrap();
    assert_eq!(detail.job.state, JobState::Queued);
    assert_eq!(
        serde_json::to_value(detail.attempts[0].state).unwrap(),
        "not_sent"
    );
    assert_eq!(detail.attempts[0].refusal, None);
    q.resolve_lost(attempt(id)).unwrap();
    drop(q);
    let q = Orchestrator::open(
        dir.path(),
        settings(),
        [
            ("a".into(), Arc::new(Pressure(a.clone())) as Arc<dyn Worker>),
            ("b".into(), b as Arc<dyn Worker>),
        ]
        .into(),
        clock(),
    )
    .unwrap();
    q.tick().unwrap();
    let detail = q.get(skipped).unwrap();
    assert_eq!(detail.job.state, JobState::Queued);
    assert_eq!(detail.attempts[1].refusal, Some(PendingReason::Pressured));
}

#[test]
fn opaque_credential_variables_never_reach_submission_storage() {
    let (dir, _w, q) = setup();
    let sentinel = "opaque-variable-sentinel";
    let mut accepted = vec![];
    for key in [
        "TOKEN",
        "CI_JOB_TOKEN",
        "CLOUDFLARE_API_TOKEN",
        "DOCKER_AUTH_CONFIG",
        "SERVICE_CREDENTIALS",
        "APP_SECRET",
        "KEY_PRIVATE_KEY",
        "APP_API_KEY",
        "APP_ACCESS_KEY",
        "APP_SECRET_KEY",
        "APP_PASSWORD",
    ] {
        let mut input = serde_json::to_value(request(key)).unwrap();
        input["spec"]["env"] = serde_json::json!({(key):sentinel});
        match serde_json::from_value::<SubmitJob>(input) {
            Ok(req) => {
                if q.submit(&req).is_ok() {
                    accepted.push(key);
                }
            }
            Err(e) => {
                assert!(e.to_string().contains(key));
                assert!(!e.to_string().contains(sentinel));
            }
        }
    }
    assert!(accepted.is_empty(), "{accepted:?}");
    assert!(q.list().unwrap().is_empty());
    let mut public = request("compute");
    public.spec = parse_yaml("name: compute\nimage: img\nsource: {mode: none}\ncommand: [test]\nresources: {cpus: 1, memory: 4GiB}\nenv: {PAD_TOKEN_ID: '0', TOKEN_BUDGET: '4096', KEY_DIM: '64', CACHE_KEY: v1}").unwrap();
    let saved = q.submit(&public).unwrap();
    assert_eq!(
        q.get(saved.id)
            .unwrap()
            .job
            .resolved
            .spec
            .env
            .values()
            .len(),
        4
    );
    drop(q);
    let bytes = std::fs::read(dir.path().join("jobs.db")).unwrap();
    assert!(
        !bytes
            .windows(sentinel.len())
            .any(|part| part == sentinel.as_bytes())
    );
}

#[test]
fn dispatch_holds_queue_slot_until_fenced_refusal() {
    let dir = tempdir().unwrap();
    let gate = Arc::new(Paused {
        w: worker(),
        ready: Barrier::new(2),
        resume: Barrier::new(2),
        after: false,
    });
    let q = Arc::new(open(
        &dir,
        gate.clone(),
        OrchestratorSettings {
            max_queued_per_submitter: 1,
            ..settings()
        },
    ));
    q.add_node(&node("node")).unwrap();
    let first = q.submit(&request("a")).unwrap().id;
    let ticking = q.clone();
    let task = thread::spawn(move || ticking.tick().unwrap());
    gate.ready.wait();
    let second = q.submit(&request("b"));
    gate.w.set_evidence(AdmissionEvidence {
        free_memory: 0,
        pressured: true,
        devices: vec![],
    });
    gate.resume.wait();
    task.join().unwrap();
    assert!(second.is_err());
    assert_eq!(q.get(first).unwrap().job.state, JobState::Queued);
    assert_eq!(q.list().unwrap().len(), 1);
}

#[test]
fn impossible_pool_and_device_requests_have_no_candidate() {
    let (_dir, _w, q) = setup();
    for (cpus, memory, gpus) in [(5, 4, 0), (1, 17, 0), (1, 4, 1)] {
        let mut req = gpu_request(&format!("need-{cpus}-{memory}-{gpus}"), gpus);
        req.spec.resources.cpus = cpus;
        req.spec.resources.memory = memory << 30;
        assert_eq!(
            q.plan(&req).unwrap().pending,
            Some(PendingReason::NoEligibleNode)
        );
        let id = q.submit(&req).unwrap().id;
        q.tick().unwrap();
        let job = q.get(id).unwrap().job;
        assert_eq!(job.bypasses, 0);
        assert_eq!(job.pending, Some(PendingReason::NoEligibleNode));
    }
}

#[test]
fn impossible_vram_floor_never_blocks_cpu_work() {
    let dir = tempdir().unwrap();
    let w = gpu_worker();
    let q = open(&dir, w.clone(), settings());
    q.add_node(&node("node")).unwrap();
    q.submit(&gpu_request("holder", 2)).unwrap();
    q.tick().unwrap();
    let mut data = gpu_evidence(4 << 30);
    for device in &mut data.devices {
        device.total_vram = Some(8 << 30);
    }
    w.set_evidence(data);
    let mut impossible = gpu_request("large", 1);
    impossible.spec.resources.min_free_vram = 16 << 30;
    let id = q.submit(&impossible).unwrap().id;
    q.submit(&request("one")).unwrap();
    let other = q.submit(&request("two")).unwrap().id;
    q.tick().unwrap();
    assert_eq!(q.get(id).unwrap().job.bypasses, 0);
    assert_eq!(
        q.get(id).unwrap().job.pending,
        Some(PendingReason::NoEligibleNode)
    );
    assert_eq!(q.get(other).unwrap().job.state, JobState::Running);
}

#[test]
fn cpu_only_pressure_does_not_hide_missing_gpu_evidence() {
    let dir = tempdir().unwrap();
    let cpu = worker();
    cpu.set_evidence(AdmissionEvidence {
        free_memory: 0,
        pressured: true,
        devices: vec![],
    });
    let gpu = gpu_worker();
    gpu.set_evidence(AdmissionEvidence {
        free_memory: 18 << 30,
        pressured: false,
        devices: vec![],
    });
    let q = Orchestrator::open(
        dir.path(),
        settings(),
        [
            ("a".into(), cpu as Arc<dyn Worker>),
            ("b".into(), gpu as Arc<dyn Worker>),
        ]
        .into(),
        clock(),
    )
    .unwrap();
    for n in ["a", "b"] {
        q.add_node(&node(n)).unwrap();
    }
    let req = gpu_request("gpu", 1);
    assert_eq!(
        q.plan(&req).unwrap().pending,
        Some(PendingReason::GpuEvidence)
    );
    let id = q.submit(&req).unwrap().id;
    q.tick().unwrap();
    assert_eq!(
        q.get(id).unwrap().job.pending,
        Some(PendingReason::GpuEvidence)
    );
}

#[test]
fn scheduler_ownership_lasts_until_handle_drop() {
    let (dir, w, q) = setup();
    q.tick().unwrap();
    let other = open(&dir, w, settings());
    assert!(other.tick().unwrap_err().message.contains("scheduler"));
    drop(q);
    other.tick().unwrap();
}

#[test]
fn poisoned_tick_requires_reopening() {
    let (dir, w, q) = setup();
    q.submit(&request("crash")).unwrap();
    drop(q);
    let q = open(&dir, Arc::new(Crash { w, after: false }), settings());
    assert!(catch_unwind(AssertUnwindSafe(|| q.tick())).is_err());
    assert!(q.tick().unwrap_err().message.contains("reopen"));
}

#[test]
fn bound_controller_before_combining_with_large_specs() {
    let dir = tempdir().unwrap();
    let result = Orchestrator::open(
        dir.path(),
        OrchestratorSettings {
            controller_id: "x".repeat(700 << 10),
            ..settings()
        },
        Default::default(),
        clock(),
    );
    assert!(result.is_err());
}

#[test]
fn repeating_an_enrollment_is_local() {
    let (_dir, w, q) = setup();
    let expected = q.nodes().unwrap().remove(0);
    w.set_enabled(false);
    assert_eq!(q.add_node(&node("node")).unwrap(), expected);
    w.set_online(false);
    assert_eq!(q.add_node(&node("node")).unwrap(), expected);
}

#[test]
fn logs_at_or_beyond_the_end_are_empty() {
    let (_dir, w, q) = setup();
    let id = q.submit(&request("log")).unwrap().id;
    q.tick().unwrap();
    w.set_logs(attempt(id), b"abc".to_vec());
    for offset in [3, 4, u64::MAX] {
        let c = q
            .logs(
                id,
                &LogQuery {
                    attempt: 1,
                    offset,
                    limit: 2,
                },
            )
            .unwrap();
        assert!(c.eof && c.bytes.is_empty());
        assert_eq!(c.next_offset, offset);
    }
}

// An earlier node is still being inspected when the stop on z commits.
// z's own post-stop inventory must not get the earlier node's exemption.
#[test]
fn cancellation_before_this_nodes_inspection_is_a_real_conflict() {
    struct Contradiction(Arc<FakeWorker>);
    impl Worker for Contradiction {
        fn call(&self, req: AgentRequest) -> Result<AgentResponse, TransportError> {
            let mut response = self.0.call(req)?;
            if let AgentReply::Inventory(i) = &mut response.reply {
                for c in &mut i.containers {
                    c.exit = None;
                }
            }
            Ok(response)
        }
    }
    for plan in [true, false] {
        let dir = tempdir().unwrap();
        let gate = Arc::new(Snapshot {
            w: worker(),
            armed: false.into(),
            ready: Barrier::new(2),
            resume: Barrier::new(2),
        });
        let q = Arc::new(
            Orchestrator::open(
                dir.path(),
                settings(),
                [
                    ("a".into(), gate.clone() as Arc<dyn Worker>),
                    (
                        "z".into(),
                        Arc::new(Contradiction(worker())) as Arc<dyn Worker>,
                    ),
                ]
                .into(),
                clock(),
            )
            .unwrap(),
        );
        for n in ["a", "z"] {
            q.add_node(&node(n)).unwrap();
        }
        let mut req = request("run");
        req.spec.placement.nodes = vec!["z".into()];
        let id = q.submit(&req).unwrap().id;
        q.tick().unwrap();
        gate.armed.store(true, std::sync::atomic::Ordering::SeqCst);
        let reading = q.clone();
        let task = thread::spawn(move || {
            if plan {
                reading.plan(&req).unwrap().pending
            } else {
                reading.tick().unwrap();
                reading.nodes().unwrap()[1].blocked
            }
        });
        gate.ready.wait();
        q.cancel(id).unwrap();
        gate.resume.wait();
        assert_eq!(task.join().unwrap(), Some(PendingReason::InventoryConflict));
    }
}

#[test]
fn oversized_device_in_hello_is_a_protocol_error() {
    let dir = tempdir().unwrap();
    let uuid = "a".repeat(MAX_FRAME_BYTES / 2 - 1024);
    let mut evidence = gpu_evidence(1 << 30);
    evidence.devices.truncate(1);
    evidence.devices[0].uuid = uuid.clone();
    let w = Arc::new(FakeWorker::new(
        WorkerPolicy {
            enabled: true,
            pool: ResourcePool {
                cpus: 1,
                memory: 8 << 30,
            },
            allowed_images: ["img".into()].into(),
            gpu_devices: [uuid].into(),
            ..Default::default()
        },
        evidence,
        clock(),
    ));
    let q = open(
        &dir,
        w.clone(),
        OrchestratorSettings {
            controller_id: "\u{1}".repeat(1024),
            ..settings()
        },
    );
    let error = q.add_node(&node("node")).unwrap_err();
    assert!(error.message.contains("protocol"));
    assert!(q.nodes().unwrap().is_empty());
    assert_eq!(w.starts(), 0);
}

#[test]
fn bounded_controller_and_resolved_inputs_fit_normal_launches() {
    let dir = tempdir().unwrap();
    let w = worker();
    let q = open(
        &dir,
        w.clone(),
        OrchestratorSettings {
            controller_id: "x".repeat(1024),
            ..settings()
        },
    );
    q.add_node(&node("node")).unwrap();
    let mut req = request("large");
    req.spec.command.push("y".repeat(400 << 10));
    let id = q.submit(&req).unwrap().id;
    q.tick().unwrap();
    assert_eq!(q.get(id).unwrap().job.state, JobState::Running);
    req.spec.command.push("z".repeat(112 << 10));
    assert!(q.plan(&req).is_err());
    assert!(q.submit(&req).is_err());
    assert_eq!(w.starts(), 1);
}

#[test]
fn forced_loss_is_durable_and_requires_a_fence_when_the_node_returns() {
    for fault in [LaunchFault::Delay, LaunchFault::LoseAfter] {
        let dir = tempdir().unwrap();
        let w = worker();
        let config = OrchestratorSettings {
            max_running_per_submitter: 1,
            ..settings()
        };
        let q = open(&dir, w.clone(), config.clone());
        q.add_node(&node("node")).unwrap();
        w.next_launch(fault);
        let id = q.submit(&request("lost")).unwrap().id;
        let a = attempt(id);
        q.tick().unwrap();
        assert!(q.force_resolve_lost(a).is_err());
        assert_eq!(q.get(id).unwrap().job.state, JobState::Uncertain);
        w.set_online(false);
        assert!(
            q.force_resolve_lost(AttemptId { job: id, number: 2 })
                .is_err()
        );
        assert_eq!(q.force_resolve_lost(a).unwrap().state, JobState::ForcedLost);
        assert!(q.force_resolve_lost(a).is_err());
        let next = q.submit(&request("next")).unwrap().id;
        q.tick().unwrap();
        assert_eq!(
            q.get(next).unwrap().job.pending,
            Some(PendingReason::Unreachable)
        );
        drop(q);

        let q = open(&dir, w.clone(), config.clone());
        let detail = q.get(id).unwrap();
        assert_eq!(detail.events.last().unwrap().state, JobState::ForcedLost);
        assert_eq!(detail.attempts[0].state, AttemptState::ForcedLost);
        assert!(detail.attempts[0].fence_pending);
        w.set_online(true);
        assert!(q.plan(&request("another")).unwrap().candidates.is_empty());
        w.lose_next_stop_reply();
        q.tick().unwrap();
        assert!(q.get(id).unwrap().attempts[0].fence_pending);
        assert!(q.get(next).unwrap().attempts.is_empty());
        assert_eq!(
            q.nodes().unwrap()[0].blocked,
            Some(PendingReason::InventoryConflict)
        );
        drop(q);

        let q = open(&dir, w.clone(), config);
        q.tick().unwrap();
        let detail = q.get(id).unwrap();
        assert!(!detail.attempts[0].fence_pending);
        assert_eq!(detail.job.state, JobState::ForcedLost);
        assert_eq!(q.get(next).unwrap().job.state, JobState::Running);
        assert_eq!(q.nodes().unwrap()[0].blocked, None);
        match fault {
            LaunchFault::Delay => {
                assert!(matches!(w.deliver_delayed(), Some(AgentReply::Refused(_))));
                assert_eq!(w.starts(), 1);
            }
            _ => {
                assert!(detail.attempts[0].exit.is_some());
                assert_eq!(w.starts(), 2);
            }
        }
    }
}

#[test]
fn forced_loss_refuses_lost_or_malformed_probe_replies() {
    struct Probe(Arc<FakeWorker>, TransportError);
    impl Worker for Probe {
        fn call(&self, req: AgentRequest) -> Result<AgentResponse, TransportError> {
            if req.worker_id.is_some() && matches!(req.command, AgentCommand::Hello) {
                return Err(self.1);
            }
            self.0.call(req)
        }
    }
    for error in [TransportError::Lost, TransportError::InvalidFrame] {
        let dir = tempdir().unwrap();
        let w = worker();
        let q = open(&dir, Arc::new(Probe(w.clone(), error)), settings());
        q.add_node(&node("node")).unwrap();
        w.next_launch(LaunchFault::Delay);
        let id = q.submit(&request("probe")).unwrap().id;
        q.tick().unwrap();
        assert!(q.force_resolve_lost(attempt(id)).is_err());
        assert_eq!(q.get(id).unwrap().job.state, JobState::Uncertain);
    }
}

#[test]
fn fencing_rechecks_uncertainty_before_committing() {
    struct Gate(Arc<FakeWorker>, Barrier, Barrier);
    impl Worker for Gate {
        fn call(&self, req: AgentRequest) -> Result<AgentResponse, TransportError> {
            if matches!(req.command, AgentCommand::Fence { .. }) {
                self.1.wait();
                self.2.wait();
            }
            self.0.call(req)
        }
    }
    let dir = tempdir().unwrap();
    let gate = Arc::new(Gate(worker(), Barrier::new(2), Barrier::new(2)));
    let q = Arc::new(open(&dir, gate.clone(), settings()));
    q.add_node(&node("node")).unwrap();
    gate.0.next_launch(LaunchFault::LoseAfter);
    let id = q.submit(&request("live")).unwrap().id;
    q.tick().unwrap();
    let owner = q.clone();
    let task = thread::spawn(move || owner.resolve_lost(attempt(id)));
    gate.1.wait();
    q.tick().unwrap();
    gate.2.wait();
    assert!(task.join().unwrap().is_err());
    assert_eq!(q.get(id).unwrap().job.state, JobState::Running);
    q.tick().unwrap();
    assert_eq!(q.get(id).unwrap().job.state, JobState::Failed);
}

#[test]
fn stale_snapshot_after_manual_fence_does_not_harm_other_jobs() {
    let dir = tempdir().unwrap();
    let gate = Arc::new(Snapshot {
        w: worker(),
        armed: false.into(),
        ready: Barrier::new(2),
        resume: Barrier::new(2),
    });
    let q = Arc::new(open(&dir, gate.clone(), settings()));
    q.add_node(&node("node")).unwrap();
    let healthy = q.submit(&request("healthy")).unwrap().id;
    q.tick().unwrap();
    gate.w.next_launch(LaunchFault::LoseAfter);
    let lost = q.submit(&request("lost")).unwrap().id;
    q.tick().unwrap();
    gate.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let ticking = q.clone();
    let task = thread::spawn(move || ticking.tick().unwrap());
    gate.ready.wait();
    q.resolve_lost(attempt(lost)).unwrap();
    gate.resume.wait();
    task.join().unwrap();
    assert_eq!(q.get(healthy).unwrap().job.state, JobState::Running);
    assert_eq!(q.nodes().unwrap()[0].blocked, None);
}

#[test]
fn wrong_fence_acknowledgement_cannot_release_capacity() {
    struct Wrong(Arc<FakeWorker>);
    impl Worker for Wrong {
        fn call(&self, req: AgentRequest) -> Result<AgentResponse, TransportError> {
            let mut response = self.0.call(req)?;
            if let AgentReply::Fenced { digest, .. } = &mut response.reply {
                digest.clear();
            }
            Ok(response)
        }
    }
    let dir = tempdir().unwrap();
    let w = worker();
    let q = open(&dir, Arc::new(Wrong(w.clone())), settings());
    q.add_node(&node("node")).unwrap();
    w.next_launch(LaunchFault::Delay);
    let id = q.submit(&request("wrong")).unwrap().id;
    q.tick().unwrap();
    assert!(q.resolve_lost(attempt(id)).is_err());
    assert_eq!(q.get(id).unwrap().job.state, JobState::Uncertain);
    assert!(q.remove_node("node").is_err());
}

#[test]
fn a_forced_fence_acknowledgement_can_supersede_a_plan_snapshot() {
    let dir = tempdir().unwrap();
    let gate = Arc::new(Snapshot {
        w: worker(),
        armed: false.into(),
        ready: Barrier::new(2),
        resume: Barrier::new(2),
    });
    let q = Arc::new(open(&dir, gate.clone(), settings()));
    q.add_node(&node("node")).unwrap();
    gate.w.next_launch(LaunchFault::LoseAfter);
    let lost = q.submit(&request("lost")).unwrap().id;
    q.tick().unwrap();
    gate.w.set_online(false);
    q.force_resolve_lost(attempt(lost)).unwrap();
    gate.w.set_online(true);
    gate.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let planner = q.clone();
    let task = thread::spawn(move || planner.plan(&request("next")).unwrap());
    gate.ready.wait();
    q.tick().unwrap();
    gate.resume.wait();
    let plan = task.join().unwrap();
    assert_eq!(plan.candidates, ["node"]);
}

#[test]
fn a_submitter_limit_cannot_make_an_impossible_request_eligible() {
    let dir = tempdir().unwrap();
    let q = open(
        &dir,
        worker(),
        OrchestratorSettings {
            max_running_per_submitter: 1,
            ..settings()
        },
    );
    q.add_node(&node("node")).unwrap();
    q.submit(&request("running")).unwrap();
    let impossible = q.submit(&gpu_request("gpu", 1)).unwrap().id;
    q.tick().unwrap();
    assert_eq!(
        q.get(impossible).unwrap().job.pending,
        Some(PendingReason::NoEligibleNode)
    );
}

// Hold the first lost launch reply until cancellation has committed, then
// keep Stop open until the scheduler has finished the rest of its batch.
#[test]
fn pending_cancel_cannot_hide_a_lost_launch_from_the_batch() {
    struct Race {
        w: Arc<FakeWorker>,
        launched: Barrier,
        release_launch: Barrier,
        stopping: Barrier,
        release_stop: Barrier,
    }
    impl Worker for Race {
        fn call(&self, req: AgentRequest) -> Result<AgentResponse, TransportError> {
            match &req.command {
                AgentCommand::Launch(launch) if launch.attempt.job == JobId(1) => {
                    let reply = self.w.call(req);
                    self.launched.wait();
                    self.release_launch.wait();
                    reply
                }
                AgentCommand::Stop { .. } => {
                    self.stopping.wait();
                    self.release_stop.wait();
                    self.w.call(req)
                }
                _ => self.w.call(req),
            }
        }
    }
    let dir = tempdir().unwrap();
    let gate = Arc::new(Race {
        w: worker(),
        launched: Barrier::new(2),
        release_launch: Barrier::new(2),
        stopping: Barrier::new(2),
        release_stop: Barrier::new(2),
    });
    let q = Arc::new(open(&dir, gate.clone(), settings()));
    q.add_node(&node("node")).unwrap();
    gate.w.next_launch(LaunchFault::Delay);
    let a = q.submit(&request("first")).unwrap().id;
    let b = q.submit(&request("second")).unwrap().id;
    let ticking = q.clone();
    let tick = thread::spawn(move || ticking.tick().unwrap());
    gate.launched.wait();
    let cancelling = q.clone();
    let stop = thread::spawn(move || cancelling.cancel(a).unwrap());
    gate.stopping.wait();
    gate.release_launch.wait();
    tick.join().unwrap();
    let first = q.get(a).unwrap();
    let second = q.get(b).unwrap();
    gate.release_stop.wait();
    assert_eq!(stop.join().unwrap().state, JobState::Cancelled);
    assert_eq!(first.job.state, JobState::CancelRequested);
    assert_eq!(second.attempts[0].state, AttemptState::NotSent);
    assert_eq!(second.job.state, JobState::Queued);
    assert_eq!(gate.w.starts(), 0);
    assert!(matches!(
        gate.w.deliver_delayed(),
        Some(AgentReply::Refused(_))
    ));
}

#[test]
fn pending_fence_prevents_removal_and_alias_enrollment() {
    let (dir, w, q) = setup();
    w.next_launch(LaunchFault::Delay);
    let id = q.submit(&request("lost")).unwrap().id;
    q.tick().unwrap();
    w.set_online(false);
    q.force_resolve_lost(attempt(id)).unwrap();
    drop(q);
    w.set_online(true);
    let q = Orchestrator::open(
        dir.path(),
        settings(),
        [
            ("node".into(), w.clone() as Arc<dyn Worker>),
            ("alias".into(), w.clone() as Arc<dyn Worker>),
        ]
        .into(),
        clock(),
    )
    .unwrap();
    assert!(q.remove_node("node").is_err());
    assert!(q.add_node(&node("alias")).is_err());
    let next = q.submit(&request("next")).unwrap().id;
    w.lose_next_stop_reply();
    q.tick().unwrap();
    assert!(q.get(next).unwrap().attempts.is_empty());
    assert!(q.get(id).unwrap().attempts[0].fence_pending);
    assert_eq!(w.starts(), 0);
    q.tick().unwrap();
    assert!(!q.get(id).unwrap().attempts[0].fence_pending);
    assert_eq!(q.get(next).unwrap().job.state, JobState::Running);
    assert!(matches!(w.deliver_delayed(), Some(AgentReply::Refused(_))));
}

#[test]
fn same_worker_cannot_enroll_twice_even_at_different_destinations() {
    let dir = tempdir().unwrap();
    let w = worker();
    let q = Orchestrator::open(
        dir.path(),
        settings(),
        [
            ("first".into(), w.clone() as Arc<dyn Worker>),
            ("other".into(), w as Arc<dyn Worker>),
        ]
        .into(),
        clock(),
    )
    .unwrap();
    let first = q.add_node(&node("first")).unwrap();
    assert!(q.add_node(&node("other")).is_err());
    assert_eq!(q.nodes().unwrap(), [first]);
}

#[test]
fn swapped_workers_cannot_clear_or_evade_a_pending_fence() {
    let dir = tempdir().unwrap();
    let a = worker();
    let b = worker();
    let pair = |first: Arc<FakeWorker>, second: Arc<FakeWorker>| {
        Orchestrator::open(
            dir.path(),
            settings(),
            [
                ("a".into(), first as Arc<dyn Worker>),
                ("b".into(), second as Arc<dyn Worker>),
            ]
            .into(),
            clock(),
        )
        .unwrap()
    };
    let q = pair(a.clone(), b.clone());
    q.add_node(&node("a")).unwrap();
    q.add_node(&node("b")).unwrap();
    a.next_launch(LaunchFault::Delay);
    let id = q.submit(&request("lost")).unwrap().id;
    q.tick().unwrap();
    a.set_online(false);
    q.force_resolve_lost(attempt(id)).unwrap();
    drop(q);
    a.set_online(true);
    let q = pair(b.clone(), a.clone());
    let mut next = request("next");
    next.spec.placement.nodes = vec!["b".into()];
    let job = q.submit(&next).unwrap().id;
    q.tick().unwrap();
    assert!(q.get(id).unwrap().attempts[0].fence_pending);
    assert!(q.get(job).unwrap().attempts.is_empty());
    assert!(q.plan(&next).unwrap().candidates.is_empty());
    assert_eq!(a.starts(), 0);
    drop(q);
    let q = pair(a.clone(), b);
    q.tick().unwrap();
    assert!(!q.get(id).unwrap().attempts[0].fence_pending);
    assert!(matches!(a.deliver_delayed(), Some(AgentReply::Refused(_))));
}

#[test]
fn impossible_free_vram_never_grants_bypass_protection() {
    let dir = tempdir().unwrap();
    let w = gpu_worker();
    let q = open(&dir, w.clone(), settings());
    q.add_node(&node("node")).unwrap();
    q.submit(&gpu_request("holder", 2)).unwrap();
    q.tick().unwrap();
    let mut live = gpu_evidence(9 << 30);
    for d in &mut live.devices {
        d.total_vram = Some(8 << 30);
    }
    w.set_evidence(live);
    let mut gpu = gpu_request("waiting", 1);
    gpu.spec.resources.min_free_vram = 8 << 30;
    let waiting = q.submit(&gpu).unwrap().id;
    q.submit(&request("first")).unwrap();
    let cpu = q.submit(&request("second")).unwrap().id;
    q.tick().unwrap();
    let job = q.get(waiting).unwrap().job;
    assert_eq!(job.pending, Some(PendingReason::GpuEvidence));
    assert_eq!(job.bypasses, 0);
    assert_eq!(q.get(cpu).unwrap().job.state, JobState::Running);
}

#[test]
fn oversized_node_names_are_refused_before_enrollment_or_placement() {
    let dir = tempdir().unwrap();
    let name = "n".repeat(129);
    let q = Orchestrator::open(
        dir.path(),
        settings(),
        [(name.clone(), worker() as Arc<dyn Worker>)].into(),
        clock(),
    )
    .unwrap();
    assert!(q.add_node(&node(&name)).is_err());
    let mut req = request("long-name");
    req.spec.placement.nodes = vec![name];
    assert!(q.submit(&req).is_err());
}

#[test]
fn oversized_advertisements_cannot_charge_a_batch_or_hide_another_node() {
    struct Oversized(Arc<FakeWorker>, bool);
    impl Worker for Oversized {
        fn call(&self, req: AgentRequest) -> Result<AgentResponse, TransportError> {
            let mut response = self.0.call(req)?;
            if let AgentReply::Inventory(inv) = &mut response.reply {
                let uuid = "D".repeat(129);
                if self.1 {
                    inv.capabilities.gpu_devices.insert(uuid);
                } else {
                    inv.evidence.devices[0].uuid = uuid;
                }
            }
            Ok(response)
        }
    }
    for in_caps in [true, false] {
        let dir = tempdir().unwrap();
        let bad = gpu_worker();
        let good = gpu_worker();
        let q = Orchestrator::open(
            dir.path(),
            settings(),
            [
                (
                    "a".into(),
                    Arc::new(Oversized(bad.clone(), in_caps)) as Arc<dyn Worker>,
                ),
                ("z".into(), good.clone() as Arc<dyn Worker>),
            ]
            .into(),
            clock(),
        )
        .unwrap();
        q.add_node(&node("a")).unwrap();
        q.add_node(&node("z")).unwrap();
        let mut req = gpu_request("large", 1);
        req.spec
            .command
            .push("x".repeat(MAX_FRAME_BYTES / 2 - 1024));
        assert_eq!(q.plan(&req).unwrap().candidates, ["z"]);
        let gpu = q.submit(&req).unwrap().id;
        let cpu = q.submit(&request("small")).unwrap().id;
        q.tick().unwrap();
        assert_eq!(
            q.nodes().unwrap()[0].blocked,
            Some(PendingReason::ProtocolMismatch)
        );
        for id in [gpu, cpu] {
            let detail = q.get(id).unwrap();
            assert_eq!(detail.attempts.len(), 1);
            assert_eq!(detail.attempts[0].node, "z");
            assert_eq!(detail.job.state, JobState::Running);
            assert_eq!(detail.job.bypasses, 0);
        }
        assert_eq!((bad.starts(), good.starts()), (0, 2));
    }
}

// A route can legitimately change after confirmation. A later live
// observation of that forced attempt must re-arm the same worker's fence.
#[test]
fn a_reopened_fence_is_bound_to_the_workers_current_route() {
    struct Reappeared(Arc<FakeWorker>, std::sync::atomic::AtomicBool);
    impl Worker for Reappeared {
        fn call(&self, req: AgentRequest) -> Result<AgentResponse, TransportError> {
            let mut response = self.0.call(req)?;
            if let AgentReply::Inventory(i) = &mut response.reply
                && self.1.swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                i.containers[0].exit = None;
            }
            Ok(response)
        }
    }
    let dir = tempdir().unwrap();
    let w = worker();
    let q = Orchestrator::open(
        dir.path(),
        settings(),
        [
            ("a".into(), w.clone() as Arc<dyn Worker>),
            (
                "b".into(),
                Arc::new(Reappeared(w.clone(), true.into())) as Arc<dyn Worker>,
            ),
        ]
        .into(),
        clock(),
    )
    .unwrap();
    q.add_node(&node("a")).unwrap();
    w.next_launch(LaunchFault::LoseAfter);
    let id = q.submit(&request("lost")).unwrap().id;
    q.tick().unwrap();
    w.set_online(false);
    q.force_resolve_lost(attempt(id)).unwrap();
    w.set_online(true);
    q.tick().unwrap();
    q.remove_node("a").unwrap();
    let b = q.add_node(&node("b")).unwrap();
    assert_eq!(b.worker_id, q.get(id).unwrap().attempts[0].worker_id);
    w.lose_next_stop_reply();
    q.tick().unwrap();
    assert!(q.get(id).unwrap().attempts[0].fence_pending);
    assert!(q.remove_node("b").is_err());
    q.tick().unwrap();
    assert!(!q.get(id).unwrap().attempts[0].fence_pending);
    assert_eq!(q.nodes().unwrap()[0].blocked, None);
}

#[test]
fn bounded_device_list_and_large_spec_fit_the_launch_frame() {
    let dir = tempdir().unwrap();
    let mut live = gpu_evidence(1 << 30);
    let mut device = live.devices[0].clone();
    live.devices = (0..MAX_GPU_DEVICES)
        .map(|n| {
            device.uuid = format!("{}{n:03}", "\u{1}".repeat(MAX_IDENTIFIER_BYTES - 3));
            device.clone()
        })
        .collect();
    let w = Arc::new(FakeWorker::new(
        WorkerPolicy {
            enabled: true,
            pool: ResourcePool {
                cpus: 1,
                memory: 8 << 30,
            },
            allowed_images: ["img".into()].into(),
            gpu_devices: live.devices.iter().map(|d| d.uuid.clone()).collect(),
            ..Default::default()
        },
        live,
        clock(),
    ));
    let q = open(
        &dir,
        w.clone(),
        OrchestratorSettings {
            controller_id: "\u{1}".repeat(1024),
            ..settings()
        },
    );
    q.add_node(&node("node")).unwrap();
    let mut req = gpu_request("large", MAX_GPU_DEVICES as u32);
    req.spec
        .command
        .push("x".repeat(MAX_FRAME_BYTES / 2 - 1024));
    let id = q.submit(&req).unwrap().id;
    q.tick().unwrap();
    assert_eq!(q.get(id).unwrap().job.state, JobState::Running);
    assert_eq!(w.starts(), 1);
}
