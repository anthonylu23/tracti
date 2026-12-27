use super::*;
use chrono::{DateTime, Utc};
use std::sync::atomic::{AtomicI64, Ordering::SeqCst};

fn at(ms: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(1_800_000_000_000 + ms).unwrap()
}

#[derive(Default, Clone)]
struct Time(Arc<AtomicI64>);
impl Time {
    fn set(&self, ms: i64) {
        self.0.store(ms, SeqCst);
    }
    fn clock(&self) -> Clock {
        let ms = self.0.clone();
        Arc::new(move || at(ms.load(SeqCst)))
    }
    fn worker(&self) -> Arc<FakeWorker> {
        Arc::new(FakeWorker::new(
            WorkerPolicy {
                enabled: true,
                pool: ResourcePool {
                    cpus: 4,
                    memory: 16 << 30,
                },
                allowed_images: ["img".into()].into(),
                ..Default::default()
            },
            AdmissionEvidence {
                free_memory: 18 << 30,
                pressured: false,
                devices: vec![],
            },
            self.clock(),
        ))
    }
    fn open(&self, dir: &tempfile::TempDir, worker: Arc<dyn Worker>) -> Orchestrator {
        let q = Orchestrator::open(
            dir.path(),
            settings(),
            [("node".into(), worker)].into(),
            self.clock(),
        )
        .unwrap();
        q.add_node(&node("node")).unwrap();
        q
    }
}

fn held(q: &Orchestrator, cpus: u32, pending: bool) {
    let node = &q.nodes().unwrap()[0];
    let r = node.reserved.as_ref().unwrap();
    assert_eq!(
        (r.cpus, r.memory, node.fence_pending),
        (cpus, u64::from(cpus) << 32, pending)
    );
}

fn stats(q: &Orchestrator) -> JobStats {
    q.stats(&JobStatsQuery::default()).unwrap()
}

#[test]
fn manual_fence_charges_confirmed_interval_and_keeps_lost_outcome() {
    let dir = tempdir().unwrap();
    let time = Time::default();
    let w = time.worker();
    let q = time.open(&dir, w.clone());
    let id = q.submit(&request("manual")).unwrap().id;
    time.set(100);
    q.tick().unwrap();
    w.set_online(false);
    time.set(150);
    q.tick().unwrap();
    held(&q, 1, false);
    w.set_online(true);
    time.set(300);
    q.resolve_lost(AttemptId { job: id, number: 1 }).unwrap();
    held(&q, 0, false);
    let a = &q.get(id).unwrap().attempts[0];
    assert_eq!(a.started_at, Some(at(100)));
    assert_eq!(a.exit.as_ref().unwrap().finished_at, at(300));
    let totals = &stats(&q).nodes["node"];
    assert_eq!(totals.attempts[&AttemptState::ManuallyLost], 1);
    assert_eq!(totals.core_ms, 200);
}

#[test]
fn late_fence_does_not_reorder_jobs_and_charges_exactly_once() {
    let dir = tempdir().unwrap();
    let time = Time::default();
    let w = time.worker();
    let q = time.open(&dir, w.clone());
    let id = q.submit(&request("first")).unwrap().id;
    time.set(10);
    q.tick().unwrap();
    w.set_online(false);
    time.set(20);
    q.tick().unwrap();
    held(&q, 1, false);
    time.set(30);
    q.force_resolve_lost(AttemptId { job: id, number: 1 })
        .unwrap();
    held(&q, 0, true);
    assert_eq!(stats(&q).nodes["node"].core_ms, 0);
    time.set(40);
    let second = q.submit(&request("second")).unwrap().id;
    q.cancel(second).unwrap();
    let latest = || {
        q.list_filtered(&JobListQuery {
            finished_limit: Some(1),
            ..Default::default()
        })
        .unwrap()[0]
            .id
    };
    assert_eq!(latest(), second);
    w.set_online(true);
    time.set(50);
    w.lose_next_stop_reply();
    q.tick().unwrap();
    held(&q, 0, true);
    time.set(80);
    // Inspect now sees the exit, but no fence acknowledgement has
    // extended the attempt's outcome window past the forced loss.
    w.lose_next_stop_reply();
    q.tick().unwrap();
    let late = q
        .stats(&JobStatsQuery {
            since: Some(at(41)),
            until: Some(at(49)),
        })
        .unwrap();
    for group in [&late.projects["alpha"], &late.nodes["node"]] {
        assert_eq!(group.core_ms, 8);
        assert!(group.jobs.is_empty() && group.attempts.is_empty());
    }
    q.tick().unwrap();
    held(&q, 0, false);
    let row = &q.list().unwrap()[0];
    let summary = row.summary.as_ref().unwrap();
    let a = summary.last_attempt.as_ref().unwrap();
    assert_eq!(a.state, AttemptState::ForcedLost);
    assert_eq!(a.started_at, Some(at(10)));
    assert_eq!(a.exit.as_ref().unwrap().finished_at, at(50));
    assert_eq!(summary.finished_at, Some(at(30)));
    assert_eq!(latest(), second);
    let before = stats(&q);
    assert_eq!(before.nodes["node"].core_ms, 40);
    assert_eq!(before.nodes["node"].attempts[&AttemptState::ForcedLost], 1);
    q.tick().unwrap();
    q.remove(id).unwrap();
    drop(q);
    assert_eq!(stats(&time.open(&dir, w)), before);
}

#[test]
fn inverted_window_is_invalid() {
    let dir = tempdir().unwrap();
    let time = Time::default();
    let q = time.open(&dir, time.worker());
    for until in [Some(at(-1)), None] {
        let err = q
            .stats(&JobStatsQuery {
                since: Some(at(1)),
                until,
            })
            .unwrap_err();
        assert_eq!(err.kind, ApiErrorKind::InvalidArgument);
    }
}

#[test]
fn cancel_during_dispatch_recovers_both_times_after_lost_stop() {
    let dir = tempdir().unwrap();
    let time = Time::default();
    let gate = Arc::new(Paused {
        w: time.worker(),
        after: true,
        ready: Barrier::new(2),
        resume: Barrier::new(2),
    });
    let q = time.open(&dir, gate.clone());
    let id = q.submit(&request("cancel")).unwrap().id;
    time.set(100);
    std::thread::scope(|s| {
        let ticking = s.spawn(|| q.tick().unwrap());
        gate.ready.wait();
        time.set(200);
        gate.w.lose_next_stop_reply();
        let result = q.cancel(id);
        gate.resume.wait();
        ticking.join().unwrap();
        assert_eq!(result.unwrap().state, JobState::CancelRequested);
    });
    held(&q, 1, false);
    assert_eq!(
        q.get(id).unwrap().attempts[0].state,
        AttemptState::Uncertain
    );
    assert_eq!(stats(&q).nodes["node"].core_ms, 0);
    drop(q);
    time.set(500);
    let q = time.open(&dir, gate.w.clone());
    q.tick().unwrap();
    held(&q, 0, false);
    let a = &q.get(id).unwrap().attempts[0];
    assert_eq!(a.state, AttemptState::Cancelled);
    // The delayed Launch was sampled at 100 and received at 200.
    // The replayed Stop cannot move that first normalized start back.
    assert_eq!(a.started_at, Some(at(200)));
    assert_eq!(a.exit.as_ref().unwrap().finished_at, at(200));
    let totals = &stats(&q).nodes["node"];
    assert_eq!((totals.core_ms, totals.memory_byte_ms), (0, 0));
    assert_eq!(gate.w.starts(), 1);
}

fn skewed(skew: i64) {
    let dir = tempdir().unwrap();
    let local = Time::default();
    let remote = Time::default();
    let w = remote.worker();
    let q = local.open(&dir, w.clone());
    let id = q.submit(&request("skew")).unwrap().id;
    local.set(100);
    remote.set(skew + 100);
    q.tick().unwrap();
    local.set(170);
    assert_eq!(stats(&q).nodes["node"].core_ms, 70);
    assert_eq!(q.get(id).unwrap().attempts[0].started_at, Some(at(100)));
    remote.set(skew + 220);
    w.finish(AttemptId { job: id, number: 1 }, 0);
    // Exit observed later, on a different exchange. Worker elapsed 120ms.
    local.set(310);
    remote.set(skew + 310);
    q.tick().unwrap();
    let a = &q.get(id).unwrap().attempts[0];
    assert_eq!(a.exit.as_ref().unwrap().finished_at, at(220));
    let slice = q
        .stats(&JobStatsQuery {
            since: Some(at(160)),
            until: Some(at(250)),
        })
        .unwrap();
    assert_eq!(slice.nodes["node"].core_ms, 60);
    q.remove(id).unwrap();
    drop(q);
    assert_eq!(stats(&local.open(&dir, w)).nodes["node"].core_ms, 120);
}

#[test]
fn worker_ahead() {
    skewed(300_000);
}
#[test]
fn worker_behind() {
    skewed(-300_000);
}

/// Strip the optional fields on the wire the way an original v1 agent would.
struct Legacy(Arc<FakeWorker>);
impl Worker for Legacy {
    fn call(&self, request: AgentRequest) -> Result<AgentResponse, TransportError> {
        let mut wire = serde_json::to_value(self.0.call(request)?).unwrap();
        wire.as_object_mut().unwrap().remove("worker_now");
        for kind in ["stopped", "fenced"] {
            if let Some(reply) = wire["reply"].get_mut(kind) {
                reply.as_object_mut().unwrap().remove("started_at");
            }
        }
        Ok(serde_json::from_value(wire).unwrap())
    }
}

#[test]
fn legacy_clock_bounds_and_absent_stop_start() {
    for skew in [-300_000, 300_000] {
        let dir = tempdir().unwrap();
        let local = Time::default();
        let remote = Time::default();
        let w = Arc::new(Legacy(remote.worker()));
        let q = local.open(&dir, w.clone());
        let id = q.submit(&request("legacy")).unwrap().id;
        local.set(100);
        remote.set(skew + 100);
        q.tick().unwrap();
        assert_eq!(q.get(id).unwrap().attempts[0].started_at, Some(at(100)));
        local.set(140);
        assert_eq!(stats(&q).nodes["node"].core_ms, 40);
        remote.set(skew + 140);
        q.cancel(id).unwrap();
        let end = if skew < 0 { 100 } else { 140 };
        check_interval(&dir, &q, id, 100, Some(end), (end - 100) as u128);
        w.0.next_launch(LaunchFault::LoseAfter);
        let lost = q.submit(&request("legacy-lost")).unwrap().id;
        q.tick().unwrap();
        local.set(200);
        remote.set(skew + 200);
        q.resolve_lost(attempt(lost)).unwrap();
        let a = &q.get(lost).unwrap().attempts[0];
        assert!(a.started_at.is_none() && a.exit.is_some());
        assert_eq!(stats(&q).nodes["node"].core_ms, (end - 100) as u128);
    }
}

#[test]
fn delayed_exit_preserves_first_start_and_raw_evidence() {
    let dir = tempdir().unwrap();
    let local = Time::default();
    let remote = Time::default();
    let w = remote.worker();
    let q = local.open(&dir, w.clone());
    let id = q.submit(&request("drift")).unwrap().id;
    local.set(100);
    remote.set(1100);
    q.tick().unwrap();
    // Delay the exit reply by 30 ms relative to the launch reply.
    remote.set(1220);
    w.finish(attempt(id), 0);
    remote.set(1260);
    local.set(290);
    q.tick().unwrap();
    check_interval(&dir, &q, id, 100, Some(250), 150);
    let range = JobStatsQuery {
        since: Some(at(100)),
        until: Some(at(150)),
    };
    assert_eq!(q.stats(&range).unwrap().nodes["node"].core_ms, 50);
    let a = &q.get(id).unwrap().attempts[0];
    assert_eq!(a.started_at, Some(at(100)));
    assert_eq!(a.exit.as_ref().unwrap().finished_at, at(250));
    q.remove(id).unwrap();
    drop(q);
    let db = rusqlite::Connection::open(dir.path().join("jobs.db")).unwrap();
    let evidence: [i64;4] = db.query_one("SELECT worker_started,worker_finished,worker_now,received FROM worker_times WHERE worker_finished IS NOT NULL",[],|r|Ok([r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?])).unwrap();
    assert_eq!(
        evidence,
        [1100, 1220, 1260, 290].map(|n| at(n).timestamp_millis())
    );
    drop(db);
    let q = local.open(&dir, w);
    assert_eq!(q.stats(&range).unwrap().nodes["node"].core_ms, 50);
}

#[test]
fn fence_supplies_both_times_after_missing_launch() {
    let dir = tempdir().unwrap();
    let local = Time::default();
    let remote = Time::default();
    let w = remote.worker();
    let q = local.open(&dir, w.clone());
    w.next_launch(LaunchFault::LoseAfter);
    let id = q.submit(&request("lost")).unwrap().id;
    local.set(10);
    remote.set(2010);
    q.tick().unwrap();
    let a = &q.get(id).unwrap().attempts[0];
    assert!(a.started_at.is_none() && a.exit.is_none());
    local.set(45);
    remote.set(2045);
    q.resolve_lost(attempt(id)).unwrap();
    let a = &q.get(id).unwrap().attempts[0];
    assert_eq!(a.started_at, Some(at(10)));
    assert_eq!(a.exit.as_ref().unwrap().finished_at, at(45));
    assert_eq!(stats(&q).nodes["node"].core_ms, 35);
}

#[test]
fn retry_on_another_node_splits_wait() {
    let dir = tempdir().unwrap();
    let time = Time::default();
    let a = time.worker();
    let b = time.worker();
    let reopen = || {
        Orchestrator::open(
            dir.path(),
            settings(),
            [
                ("a".into(), Arc::new(Pressure(a.clone())) as Arc<dyn Worker>),
                ("b".into(), b.clone() as Arc<dyn Worker>),
            ]
            .into(),
            time.clock(),
        )
        .unwrap()
    };
    let q = reopen();
    q.add_node(&node("a")).unwrap();
    let id = q.submit(&request("retry")).unwrap().id;
    time.set(20);
    q.tick().unwrap();
    assert_eq!(q.get(id).unwrap().job.state, JobState::Queued);
    q.add_node(&node("b")).unwrap();
    time.set(90);
    q.tick().unwrap();
    time.set(240);
    b.finish(AttemptId { job: id, number: 2 }, 0);
    time.set(270);
    q.tick().unwrap();
    drop(q);
    let q = reopen();
    let full = stats(&q);
    let first = &full.nodes["a"];
    let second = &full.nodes["b"];
    assert_eq!((first.queue_wait_ms, first.core_ms), (20, 0));
    assert_eq!(first.attempts, [(AttemptState::Failed, 1)].into());
    assert_eq!(
        (second.queue_wait_ms, second.core_ms, second.memory_byte_ms),
        (70, 150, 150 << 32)
    );
    assert_eq!(second.attempts, [(AttemptState::Succeeded, 1)].into());
    let project = &full.projects["alpha"];
    assert_eq!(project.jobs, [(JobState::Succeeded, 1)].into());
    assert_eq!((project.queue_wait_ms, project.core_ms), (90, 150));
    let slice = q
        .stats(&JobStatsQuery {
            since: Some(at(10)),
            until: Some(at(150)),
        })
        .unwrap();
    assert_eq!(slice.nodes["a"].queue_wait_ms, 10);
    assert_eq!(slice.nodes["b"].queue_wait_ms, 70);
    assert_eq!(slice.nodes["b"].core_ms, 60);
    q.remove(id).unwrap();
    drop(q);
    assert_eq!(stats(&reopen()), full);
}

// Check the attempt, the retained accounting row and both public reads.
// All fixtures here contain one job, one attempt and a one-core reservation.
fn check_interval(
    dir: &TempDir,
    q: &Orchestrator,
    id: JobId,
    start: i64,
    end: Option<i64>,
    ms: u128,
) {
    let db = rusqlite::Connection::open(dir.path().join("jobs.db")).unwrap();
    for sql in [
        "SELECT started,finished FROM attempts",
        "SELECT started,finished FROM job_accounting WHERE number=1 ORDER BY seq DESC LIMIT 1",
    ] {
        let pair: (i64, Option<i64>) = db
            .query_one(sql, [], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap();
        assert_eq!(
            pair,
            (
                at(start).timestamp_millis(),
                end.map(|e| at(e).timestamp_millis())
            )
        );
    }
    let detail = q.get(id).unwrap();
    let list = q.list().unwrap();
    for a in [
        &detail.attempts[0],
        list[0]
            .summary
            .as_ref()
            .unwrap()
            .last_attempt
            .as_ref()
            .unwrap(),
    ] {
        assert_eq!(a.started_at, Some(at(start)));
        assert_eq!(a.exit.as_ref().map(|e| e.finished_at), end.map(at));
        assert!(at(start) >= a.dispatched_at);
    }
    let full = stats(q);
    assert_eq!(full.nodes["node"].core_ms, ms);
    assert_eq!(full.projects["alpha"].core_ms, ms);
    assert_eq!(full.nodes["node"].memory_byte_ms, ms << 32);
}

struct LaunchReply {
    worker: Arc<FakeWorker>,
    local: Time,
    sample: i64,
    receipt: i64,
}
impl Worker for LaunchReply {
    fn call(&self, request: AgentRequest) -> Result<AgentResponse, TransportError> {
        let mut reply = self.worker.call(request)?;
        if matches!(reply.reply, AgentReply::Launched { .. }) {
            reply.worker_now = Some(at(self.sample));
            self.local.set(self.receipt);
        }
        Ok(reply)
    }
}

fn step_during_execution(step: i64) {
    let dir = tempdir().unwrap();
    let local = Time::default();
    let remote = Time::default();
    let worker = remote.worker();
    let q = local.open(
        &dir,
        Arc::new(LaunchReply {
            worker: worker.clone(),
            local: local.clone(),
            sample: 10,
            receipt: 10,
        }),
    );
    let id = q.submit(&request("step")).unwrap().id;
    remote.set(10);
    q.tick().unwrap(); // dispatch at 0
    remote.set(20 + step);
    worker.finish(attempt(id), 0);
    remote.set(100 + step);
    local.set(100);
    q.tick().unwrap();
    check_interval(&dir, &q, id, 10, Some(20), 10);
    // Fixed clock, same ledger snapshot. Split strictly inside the run.
    let slice = |a, b| {
        q.stats(&JobStatsQuery {
            since: Some(at(a)),
            until: Some(at(b)),
        })
        .unwrap()
        .nodes["node"]
            .clone()
    };
    let (left, right, whole) = (slice(0, 13), slice(13, 100), slice(0, 100));
    assert_eq!((left.core_ms, right.core_ms), (3, 7));
    assert_eq!(left.core_ms + right.core_ms, whole.core_ms);
    assert_eq!(
        left.memory_byte_ms + right.memory_byte_ms,
        whole.memory_byte_ms
    );
}
#[test]
fn worker_clock_steps_forward() {
    step_during_execution(40);
}
#[test]
fn worker_clock_steps_backward() {
    step_during_execution(-40);
}

#[test]
fn delayed_launch_prompt_exit_and_queue_rollback() {
    for (receipt, observed, expected) in [(215, 220, 210), (90, 95, 100)] {
        let dir = tempdir().unwrap();
        let local = Time::default();
        let remote = Time::default();
        let worker = remote.worker();
        let q = local.open(
            &dir,
            Arc::new(LaunchReply {
                worker: worker.clone(),
                local: local.clone(),
                sample: 115,
                receipt,
            }),
        );
        let id = q.submit(&request("delay")).unwrap().id;
        local.set(100);
        remote.set(110);
        q.tick().unwrap();
        remote.set(120);
        worker.finish(attempt(id), 0);
        remote.set(220);
        local.set(observed);
        q.tick().unwrap();
        local.set(300);
        check_interval(&dir, &q, id, expected, Some(expected), 0);
        drop(q);
        check_interval(
            &dir,
            &local.open(&dir, worker),
            id,
            expected,
            Some(expected),
            0,
        );
    }
}

#[test]
fn repeated_running_and_cancel_intent_keep_first_start_after_restart() {
    let dir = tempdir().unwrap();
    let time = Time::default();
    let worker = time.worker();
    let q = time.open(
        &dir,
        Arc::new(LaunchReply {
            worker: worker.clone(),
            local: time.clone(),
            sample: 100,
            receipt: 150,
        }),
    );
    let id = q.submit(&request("restart")).unwrap().id;
    time.set(100);
    q.tick().unwrap();
    worker.set_online(false);
    time.set(200);
    q.tick().unwrap();
    worker.set_online(true);
    time.set(300);
    q.tick().unwrap();
    drop(q);
    time.set(400);
    let q = time.open(&dir, worker.clone()).serving();
    check_interval(&dir, &q, id, 150, None, 250);
    assert_eq!(q.cancel(id).unwrap().state, JobState::CancelRequested);
    check_interval(&dir, &q, id, 150, None, 250);
    drop(q);
    check_interval(&dir, &time.open(&dir, worker), id, 150, None, 250);
}

#[test]
fn lost_rearmed_fence_and_contradictory_ack_cannot_extend_exit() {
    struct Reappeared(Arc<FakeWorker>);
    impl Worker for Reappeared {
        fn call(&self, request: AgentRequest) -> Result<AgentResponse, TransportError> {
            let mut reply = self.0.call(request)?;
            match &mut reply.reply {
                AgentReply::Inventory(i) => {
                    for c in &mut i.containers {
                        c.exit = None;
                    }
                }
                AgentReply::Fenced {
                    started_at,
                    exit: Some(e),
                    ..
                } => {
                    *started_at = Some(at(400));
                    e.finished_at = at(600);
                }
                _ => {}
            }
            Ok(reply)
        }
    }
    let dir = tempdir().unwrap();
    let local = Time::default();
    let remote = Time::default();
    let w = remote.worker();
    let q = local.open(&dir, w.clone());
    let id = q.submit(&request("rearm")).unwrap().id;
    local.set(100);
    remote.set(100);
    q.tick().unwrap();
    w.set_online(false);
    local.set(150);
    q.tick().unwrap();
    q.force_resolve_lost(attempt(id)).unwrap();
    w.set_online(true);
    local.set(200);
    remote.set(500);
    q.tick().unwrap();
    held(&q, 0, false);
    check_interval(&dir, &q, id, 100, Some(200), 100);
    drop(q);
    let q = local.open(&dir, Arc::new(Reappeared(w.clone())));
    local.set(500);
    w.lose_next_stop_reply();
    q.tick().unwrap();
    held(&q, 0, true);
    check_interval(&dir, &q, id, 100, Some(200), 100);
    local.set(600);
    remote.set(600);
    q.tick().unwrap();
    held(&q, 0, false);
    check_interval(&dir, &q, id, 100, Some(200), 100);
    let db = rusqlite::Connection::open(dir.path().join("jobs.db")).unwrap();
    let evidence: [i64;4] = db.query_one("SELECT worker_started,worker_finished,worker_now,received FROM worker_times WHERE worker_finished IS NOT NULL ORDER BY seq DESC LIMIT 1",[],|r|Ok([r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?])).unwrap();
    assert_eq!(
        evidence,
        [400, 600, 600, 600].map(|n| at(n).timestamp_millis())
    );
}

#[test]
fn changed_running_reading_is_evidence_only_and_receipt_precedes_application() {
    struct Revised(Arc<FakeWorker>, Time);
    impl Worker for Revised {
        fn call(&self, request: AgentRequest) -> Result<AgentResponse, TransportError> {
            let mut reply = self.0.call(request)?;
            if let AgentReply::Inventory(i) = &mut reply.reply
                && let Some(c) = i.containers.first_mut()
            {
                c.started_at = Some(at(125));
                self.1.set(200);
            }
            Ok(reply)
        }
    }
    let dir = tempdir().unwrap();
    let local = Time::default();
    let remote = Time::default();
    let w = remote.worker();
    let worker = Arc::new(Revised(w.clone(), local.clone()));
    let ms = local.0.clone();
    let q = Orchestrator::open(
        dir.path(),
        settings(),
        [("node".into(), worker as Arc<dyn Worker>)].into(),
        Arc::new(move || {
            // Receipt at 200, but reconciliation cannot run until 500.
            let n = ms.load(SeqCst);
            if n == 200 {
                ms.store(500, SeqCst);
            }
            at(n)
        }),
    )
    .unwrap();
    q.add_node(&node("node")).unwrap();
    let id = q.submit(&request("revised")).unwrap().id;
    local.set(100);
    remote.set(100);
    q.tick().unwrap();
    remote.set(160);
    q.tick().unwrap();
    check_interval(&dir, &q, id, 100, None, 400);
    let db = rusqlite::Connection::open(dir.path().join("jobs.db")).unwrap();
    let evidence: [i64; 3] = db
        .query_one(
            "SELECT worker_started,worker_now,received FROM worker_times ORDER BY seq DESC LIMIT 1",
            [],
            |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?]),
        )
        .unwrap();
    assert_eq!(evidence, [125, 160, 200].map(|n| at(n).timestamp_millis()));
    remote.set(170);
    w.finish(attempt(id), 0);
    remote.set(190);
    q.tick().unwrap();
    check_interval(&dir, &q, id, 100, Some(180), 80);
}

#[test]
fn confirmed_exit_without_a_start_is_visible_but_charges_nothing() {
    struct ExitOnly(Arc<FakeWorker>);
    impl Worker for ExitOnly {
        fn call(&self, request: AgentRequest) -> Result<AgentResponse, TransportError> {
            let mut reply = self.0.call(request)?;
            match &mut reply.reply {
                AgentReply::Launched { container, .. } => container.started_at = None,
                AgentReply::Inventory(i) => {
                    for c in &mut i.containers {
                        c.started_at = None;
                    }
                }
                _ => {}
            }
            Ok(reply)
        }
    }
    for fast in [true, false] {
        let dir = tempdir().unwrap();
        let time = Time::default();
        let worker = time.worker();
        let q = time.open(&dir, Arc::new(ExitOnly(worker.clone())));
        let id = q.submit(&request("no-start")).unwrap().id;
        time.set(100);
        worker.next_launch(if fast {
            LaunchFault::FastExit(0)
        } else {
            LaunchFault::LoseAfter
        });
        q.tick().unwrap();
        if !fast {
            time.set(150);
            worker.finish(attempt(id), 0);
            time.set(200);
            q.tick().unwrap();
        }
        let detail = q.get(id).unwrap();
        assert_eq!(detail.job.state, JobState::Succeeded);
        let a = &detail.attempts[0];
        assert!(a.started_at.is_none());
        assert_eq!(
            a.exit.as_ref().unwrap().finished_at,
            at(if fast { 100 } else { 150 })
        );
        let rows = q.list().unwrap();
        assert_eq!(
            rows[0].summary.as_ref().unwrap().last_attempt.as_ref(),
            Some(a)
        );
        assert_eq!(stats(&q).nodes["node"].core_ms, 0);
    }
}

// An acknowledgement already in flight wins over the later Stop or Fence
// for timing, even if the queue owner changed before it came back.
struct PausedTiming {
    worker: Arc<FakeWorker>,
    inspect: bool,
    exit_only: bool,
    ready: Barrier,
    resume: Barrier,
    paused: std::sync::atomic::AtomicBool,
}

impl Worker for PausedTiming {
    fn call(&self, request: AgentRequest) -> Result<AgentResponse, TransportError> {
        let mut reply = self.worker.call(request)?;
        let pause = match &mut reply.reply {
            AgentReply::Launched { .. } => !self.inspect,
            AgentReply::Inventory(inv) => self.inspect && !inv.containers.is_empty(),
            AgentReply::Stopped { started_at, .. } | AgentReply::Fenced { started_at, .. } => {
                if self.exit_only {
                    *started_at = None;
                }
                false
            }
            _ => false,
        };
        if pause && !self.paused.swap(true, SeqCst) {
            self.ready.wait();
            self.resume.wait();
        }
        Ok(reply)
    }
}

fn timing_race(inspect: bool, exit_only: bool, resolution: bool) {
    let dir = tempdir().unwrap();
    let local = Time::default();
    let remote = Time::default();
    let gate = Arc::new(PausedTiming {
        worker: remote.worker(),
        inspect,
        exit_only,
        ready: Barrier::new(2),
        resume: Barrier::new(2),
        paused: false.into(),
    });
    let q = local.open(&dir, gate.clone()).serving();
    let id = q.submit(&request("timing")).unwrap().id;
    local.set(100);
    remote.set(1100);
    if inspect {
        gate.worker.next_launch(LaunchFault::LoseAfter);
        q.tick().unwrap();
        remote.set(1120);
        gate.worker.finish(attempt(id), 0);
        remote.set(1140);
    }
    std::thread::scope(|s| {
        let ticking = s.spawn(|| q.tick());
        gate.ready.wait();
        local.set(120);
        let intent = if resolution {
            q.resolve_lost(attempt(id))
        } else {
            q.cancel(id)
        };
        // Launch sample 1100, receipt 150. Inspect sample 1140, receipt
        // 190. Both convert the raw 1100 to 150.
        local.set(if inspect { 190 } else { 150 });
        gate.resume.wait();
        intent.unwrap();
        ticking.join().unwrap().unwrap();
    });
    let detail = q.get(id).unwrap();
    assert_eq!(
        detail.job.state,
        if resolution {
            JobState::Uncertain
        } else {
            JobState::CancelRequested
        }
    );
    assert_eq!(
        detail.resolution_requested,
        resolution.then_some(attempt(id))
    );
    held(&q, 1, false);
    check_interval(
        &dir,
        &q,
        id,
        150,
        inspect.then_some(170),
        if inspect { 20 } else { 0 },
    );
    // Stop or Fence uses a different offset. Re-normalizing the start
    // here would give 250, and the old Inspect exit would become 270.
    local.set(300);
    remote.set(1150);
    q.tick().unwrap();
    held(&q, 0, false);
    assert_eq!(
        q.get(id).unwrap().job.state,
        if resolution {
            JobState::ManuallyLost
        } else {
            JobState::Cancelled
        }
    );
    let (end, charge) = if inspect { (170, 20) } else { (300, 150) };
    check_interval(&dir, &q, id, 150, Some(end), charge);
    drop(q);
    check_interval(
        &dir,
        &local.open(&dir, gate.worker.clone()),
        id,
        150,
        Some(end),
        charge,
    );
}

#[test]
fn launch_receipt_precedes_stop_under_cancellation() {
    for exit_only in [false, true] {
        timing_race(false, exit_only, false);
    }
}

#[test]
fn inspect_receipt_precedes_stop_under_cancellation() {
    for exit_only in [false, true] {
        timing_race(true, exit_only, false);
    }
}

#[test]
fn inspect_receipt_precedes_fence_during_resolution() {
    timing_race(true, true, true);
}

fn blocked_timing_write(launch_first: bool) {
    struct Replies {
        worker: Arc<FakeWorker>,
        launch: Barrier,
        stop: Barrier,
    }
    impl Worker for Replies {
        fn call(&self, request: AgentRequest) -> Result<AgentResponse, TransportError> {
            let reply = self.worker.call(request)?;
            let gate = match reply.reply {
                AgentReply::Launched { .. } => &self.launch,
                AgentReply::Stopped { .. } => &self.stop,
                _ => return Ok(reply),
            };
            gate.wait();
            gate.wait();
            Ok(reply)
        }
    }
    let dir = tempdir().unwrap();
    let time = Time::default();
    let replies = Arc::new(Replies {
        worker: time.worker(),
        launch: Barrier::new(2),
        stop: Barrier::new(2),
    });
    let q = time.open(&dir, replies.worker.clone());
    let a = q.submit(&request("cancel")).unwrap().id;
    q.tick().unwrap();
    let b = q.submit(&request("launch")).unwrap().id;
    drop(q);

    let (sampled, samples) = std::sync::mpsc::channel();
    let ms = time.0.clone();
    let q = Orchestrator::open(
        dir.path(),
        settings(),
        [("node".into(), replies.clone() as Arc<dyn Worker>)].into(),
        Arc::new(move || {
            let n = ms.load(SeqCst);
            if n >= 300 {
                sampled.send(thread::current().id()).unwrap();
            }
            at(n)
        }),
    )
    .unwrap();
    let writer = rusqlite::Connection::open(dir.path().join("jobs.db")).unwrap();
    time.set(200);
    thread::scope(|s| {
        let tick = s.spawn(|| q.tick().unwrap());
        replies.launch.wait();
        let cancel = s.spawn(|| q.cancel(a).unwrap());
        replies.stop.wait();
        let (first, second, second_id) = if launch_first {
            (&replies.launch, &replies.stop, cancel.thread().id())
        } else {
            (&replies.stop, &replies.launch, tick.thread().id())
        };
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        time.set(300);
        first.wait();
        samples.recv().unwrap();
        time.set(400);
        second.wait();
        // The second receipt must be sampled while the writer is still
        // held. Advance time before unblocking either commit.
        while let Ok(id) = samples.recv_timeout(std::time::Duration::from_millis(500)) {
            if id == second_id {
                break;
            }
        }
        time.set(500);
        writer.execute_batch("ROLLBACK").unwrap();
    });
    let exit = q.get(a).unwrap().attempts[0].exit.clone().unwrap();
    let start = q.get(b).unwrap().attempts[0].started_at.unwrap();
    assert_eq!(exit.finished_at, at(if launch_first { 400 } else { 300 }));
    assert_eq!(start, at(if launch_first { 300 } else { 400 }));
}

#[test]
fn direct_stop_receipt_precedes_blocked_launch_write() {
    blocked_timing_write(true);
}

#[test]
fn launch_receipt_precedes_blocked_stop_write() {
    blocked_timing_write(false);
}

#[test]
fn retired_launch_reply_writes_no_evidence_after_reenrollment() {
    let dir = tempdir().unwrap();
    let time = Time::default();
    let worker = time.worker();
    let client = time.open(&dir, Arc::new(Legacy(worker.clone())));
    let original = client.nodes().unwrap().remove(0);
    let ready = Arc::new(Barrier::new(2));
    let gate = ready.clone();
    let clock = time.clock();
    let q = Orchestrator::open(
        dir.path(),
        settings(),
        [("node".into(), worker.clone() as Arc<dyn Worker>)].into(),
        Arc::new(move || {
            // Pause at receipt, after the transport and its last lease check.
            let receipt = clock();
            if receipt == at(0) && worker.starts() == 1 {
                gate.wait();
                gate.wait();
            }
            receipt
        }),
    )
    .unwrap();
    let id = q.submit(&request("retired")).unwrap().id;
    thread::scope(|s| {
        s.spawn(|| q.tick().unwrap());
        ready.wait();
        time.set(100);
        let replace = || {
            client.cancel(id)?;
            client.remove_node("node")?;
            client.add_node(&node("node"))
        };
        let result = replace();
        ready.wait();
        let current = result.unwrap();
        assert_eq!(current.worker_id, original.worker_id);
        assert_ne!(current.generation, original.generation);
    });
    let db = rusqlite::Connection::open(dir.path().join("jobs.db")).unwrap();
    let count: u32 = db
        .query_one("SELECT count(*) FROM worker_times", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 1); // Only the exit-only Stop from the client.
    let detail = client.get(id).unwrap();
    assert_eq!(detail.job.state, JobState::Cancelled);
    assert!(detail.attempts[0].started_at.is_none());
    assert_eq!(
        detail.attempts[0].exit.as_ref().unwrap().finished_at,
        at(100)
    );
}

#[test]
fn timing_only_exit_preserves_window_counts_during_cancellation() {
    let dir = tempdir().unwrap();
    let time = Time::default();
    let gate = Arc::new(Snapshot {
        w: time.worker(),
        armed: false.into(),
        ready: Barrier::new(2),
        resume: Barrier::new(2),
    });
    let q = time.open(&dir, gate.clone()).serving();
    let id = q.submit(&request("pending")).unwrap().id;
    q.tick().unwrap();
    time.set(100);
    gate.w.finish(attempt(id), 0);
    time.set(200);
    gate.armed.store(true, SeqCst);
    let window = JobStatsQuery {
        since: Some(at(120)),
        until: Some(at(180)),
    };
    let before = thread::scope(|s| {
        s.spawn(|| q.tick().unwrap());
        gate.ready.wait();
        let result = q.cancel(id).and_then(|_| q.stats(&window));
        gate.resume.wait();
        result.unwrap()
    });
    let after = q.stats(&window).unwrap();
    assert_eq!(q.get(id).unwrap().job.state, JobState::CancelRequested);
    held(&q, 1, false);
    for totals in [&before, &after] {
        for group in [&totals.projects["alpha"], &totals.nodes["node"]] {
            assert_eq!(group.jobs, [(JobState::CancelRequested, 1)].into());
            assert_eq!(group.attempts, [(AttemptState::CancelRequested, 1)].into());
        }
    }
    assert_eq!(before.nodes["node"].core_ms, 60);
    assert_eq!(after.nodes["node"].core_ms, 0);
    check_interval(&dir, &q, id, 0, Some(100), 100);
}

#[test]
fn terminal_inventory_retains_contradictions_through_removal_intent() {
    struct Changed(Arc<FakeWorker>);
    impl Worker for Changed {
        fn call(&self, request: AgentRequest) -> Result<AgentResponse, TransportError> {
            let mut reply = self.0.call(request)?;
            if let AgentReply::Inventory(i) = &mut reply.reply {
                for c in &mut i.containers {
                    c.started_at = Some(at(25));
                    c.exit.as_mut().unwrap().finished_at = at(30);
                }
            }
            Ok(reply)
        }
    }
    let dir = tempdir().unwrap();
    let time = Time::default();
    let w = time.worker();
    let q = time.open(&dir, Arc::new(Changed(w.clone()))).serving();
    let id = q.submit(&request("terminal")).unwrap().id;
    time.set(10);
    w.next_launch(LaunchFault::FastExit(0));
    q.tick().unwrap();
    time.set(50);
    q.remove(id).unwrap();
    q.tick().unwrap();
    check_interval(&dir, &q, id, 10, Some(10), 0);
    assert_eq!(q.get(id).unwrap().job.state, JobState::Succeeded);
    held(&q, 0, false);
    q.tick().unwrap();
    let db = rusqlite::Connection::open(dir.path().join("jobs.db")).unwrap();
    let raw:[i64;4]=db.query_one("SELECT worker_started,worker_finished,worker_now,received FROM worker_times ORDER BY seq DESC LIMIT 1",[],|r|Ok([r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?])).unwrap();
    assert_eq!(raw, [25, 30, 50, 50].map(|ms| at(ms).timestamp_millis()));
}

struct Drift(Arc<FakeWorker>, AtomicI64);
impl Worker for Drift {
    fn call(&self, request: AgentRequest) -> Result<AgentResponse, TransportError> {
        let mut r = self.0.call(request)?;
        if let AgentReply::Inventory(i) = &mut r.reply {
            for c in &mut i.containers {
                c.started_at = Some(at(self.1.fetch_add(1, SeqCst)));
            }
        }
        Ok(r)
    }
}

#[test]
fn exhausted_readings_still_commit_the_stop_transition() {
    let dir = tempdir().unwrap();
    let time = Time::default();
    let w = Arc::new(Drift(time.worker(), AtomicI64::new(1)));
    let q = time.open(&dir, w.clone()).serving();
    let id = q.submit(&request("drift-cancel")).unwrap().id;
    q.tick().unwrap();
    time.set(50);
    for _ in 0..4 {
        q.tick().unwrap();
    }
    // Stop executes but its reply is lost. Inspect supplies the exit
    // with a different start before the next Stop can confirm cancellation.
    time.set(100);
    q.cancel(id).unwrap();
    w.0.lose_next_stop_reply();
    q.tick().unwrap();
    let db = rusqlite::Connection::open(dir.path().join("jobs.db")).unwrap();
    let readings = || {
        db.query_one("SELECT count(*) FROM worker_times", [], |r| {
            r.get::<_, u32>(0)
        })
        .unwrap()
    };
    assert_eq!(readings(), 6);
    assert_eq!(q.get(id).unwrap().job.state, JobState::CancelRequested);
    check_interval(&dir, &q, id, 0, Some(100), 100);
    held(&q, 1, false);

    time.set(150);
    q.tick().unwrap();
    let detail = q.get(id).unwrap();
    assert_eq!(detail.job.state, JobState::Cancelled);
    assert_eq!(detail.attempts[0].state, AttemptState::Cancelled);
    assert_eq!(
        stats(&q).nodes["node"].attempts[&AttemptState::Cancelled],
        1
    );
    assert_eq!(readings(), 6);
    check_interval(&dir, &q, id, 0, Some(100), 100);
    held(&q, 0, false);
}

#[test]
fn exit_before_start_bounds_the_later_start() {
    struct ExitFirst(Arc<FakeWorker>);
    impl Worker for ExitFirst {
        fn call(&self, request: AgentRequest) -> Result<AgentResponse, TransportError> {
            let mut r = self.0.call(request)?;
            match &mut r.reply {
                AgentReply::Launched { container, .. } => container.started_at = None,
                AgentReply::Inventory(i) => {
                    for c in &mut i.containers {
                        c.started_at = Some(at(80));
                    }
                }
                _ => {}
            }
            Ok(r)
        }
    }
    let dir = tempdir().unwrap();
    let time = Time::default();
    let w = time.worker();
    w.next_launch(LaunchFault::FastExit(0));
    let q = time.open(&dir, Arc::new(ExitFirst(w)));
    let id = q.submit(&request("exit-first")).unwrap().id;
    time.set(20);
    q.tick().unwrap();
    let a = &q.get(id).unwrap().attempts[0];
    assert!(a.started_at.is_none());
    assert_eq!(a.exit.as_ref().unwrap().finished_at, at(20));
    time.set(100);
    q.tick().unwrap();
    check_interval(&dir, &q, id, 20, Some(20), 0);
}

#[test]
fn changing_inspect_times_are_bounded_across_restart_and_removal() {
    let dir = tempdir().unwrap();
    let time = Time::default();
    let w = Arc::new(Drift(time.worker(), AtomicI64::new(1)));
    let q = time.open(&dir, w.clone());
    let id = q.submit(&request("drift")).unwrap().id;
    q.tick().unwrap();
    time.set(100);
    for _ in 0..4 {
        q.tick().unwrap();
    }
    let db = rusqlite::Connection::open(dir.path().join("jobs.db")).unwrap();
    let rows = || -> [i64; 3] {
        db.query_one("SELECT (SELECT count(*) FROM worker_times),(SELECT count(*) FROM events),(SELECT count(*) FROM job_accounting)",[],|r|Ok([r.get(0)?,r.get(1)?,r.get(2)?])).unwrap()
    };
    let snapshot = |q: &Orchestrator| (q.get(id).unwrap(), q.list().unwrap(), stats(q), rows());
    let before = snapshot(&q);
    assert_eq!(before.3[0], 5);
    drop(q);
    let q = time.open(&dir, w.clone());
    for _ in 0..8 {
        q.tick().unwrap();
    }
    assert_eq!(rows(), before.3);
    assert_eq!(snapshot(&q), before);
    w.0.finish(attempt(id), 0);
    q.tick().unwrap();
    check_interval(&dir, &q, id, 0, Some(100), 100);
    let ended = snapshot(&q);
    assert_eq!(ended.3[0], 6);
    for _ in 0..8 {
        q.tick().unwrap();
    }
    assert_eq!(snapshot(&q), ended);
    q.remove(id).unwrap();
    q.tick().unwrap();
    assert_eq!(rows()[0], 6);
    assert_eq!(stats(&q), ended.2);
}

#[test]
fn out_of_range_job_ids_are_not_found() {
    let dir = tempdir().unwrap();
    let time = Time::default();
    let q = time.open(&dir, time.worker());
    for id in [JobId(1 << 63), JobId(u64::MAX)] {
        assert_eq!(
            q.get(id).unwrap_err().kind,
            tracti_model::ApiErrorKind::NotFound
        );
        assert_eq!(
            q.cancel(id).unwrap_err().kind,
            tracti_model::ApiErrorKind::NotFound
        );
        assert_eq!(
            q.remove(id).unwrap_err().kind,
            tracti_model::ApiErrorKind::NotFound
        );
    }
}
