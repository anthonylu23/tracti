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
    assert_eq!(a.started_at, Some(at(100)));
    assert_eq!(a.exit.as_ref().unwrap().finished_at, at(200));
    let totals = &stats(&q).nodes["node"];
    assert_eq!((totals.core_ms, totals.memory_byte_ms), (100, 100 << 32));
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
