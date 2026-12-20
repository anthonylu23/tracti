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

fn settings() -> OrchestratorSettings {
    OrchestratorSettings {
        controller_id: "owner".into(),
        max_queued_per_submitter: 32,
        max_running_per_submitter: 8,
        bypass_limit: 1,
    }
}

fn open(dir: &TempDir, w: Arc<dyn Worker>, settings: OrchestratorSettings) -> Orchestrator {
    Orchestrator::open(dir.path(), settings, [("node".into(), w)].into(), clock()).unwrap()
}

fn setup() -> (TempDir, Arc<FakeWorker>, Orchestrator) {
    let dir = tempdir().unwrap();
    let w = worker();
    let q = open(&dir, w.clone(), settings());
    q.add_node("node").unwrap();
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
    q.add_node("a").unwrap();
    q.add_node("b").unwrap();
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
        Some(PendingReason::CpuPool)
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
    req.spec.secrets = vec![SecretName::try_from("HF_TOKEN".to_string()).unwrap()];
    let sentinel = "private-test-value";
    assert!(
        Environment::try_from(
            [("HF_TOKEN".into(), sentinel.into())]
                .into_iter()
                .collect::<std::collections::BTreeMap<_, _>>()
        )
        .is_err()
    );
    w.next_launch(LaunchFault::FastExit(7));
    let id = q.submit(&req).unwrap().id;
    q.tick().unwrap();
    w.set_logs(attempt(id), b"hello-log-sentinel".to_vec());
    let mut query = LogQuery {
        attempt: attempt(id),
        offset: 0,
        limit: 5,
    };
    let chunk = q.logs(&query).unwrap();
    assert_eq!(chunk.bytes, b"hello");
    assert_eq!(chunk.next_offset, 5);
    assert!(!chunk.eof);
    query.limit = MAX_CHUNK_BYTES + 1;
    assert!(q.logs(&query).is_err());
    q.tick().unwrap();
    let detail = q.get(id).unwrap();
    assert_eq!(detail.job.state, JobState::Failed);
    assert_eq!(detail.attempts[0].exit.as_ref().unwrap().code, 7);
    assert_eq!(w.starts(), 1);
    let output = serde_json::to_string(&(req, detail, q.list().unwrap())).unwrap();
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
        other_q.add_node("node").unwrap_err().kind,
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
        q.add_node("node").unwrap();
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
    q.add_node("node").unwrap();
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
    assert_eq!(w.starts(), 2);
    assert_eq!(q.get(a).unwrap().job.state, JobState::Uncertain);
    assert_eq!(
        q.get(b).unwrap().job.pending,
        Some(PendingReason::SubmitterLimit)
    );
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
