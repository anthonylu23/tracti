mod common;
use common::*;
use sha2::{Digest, Sha256};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU32, Ordering::SeqCst},
};
use tracti_jobs::{FakeWorker as TestWorker, *};
use tracti_model::jobs::*;

#[derive(Default)]
struct Faults {
    pause: std::sync::Mutex<Option<Pause>>,
    chunks: AtomicU32,
    missing: AtomicBool,
    spawn_failure: AtomicBool,
    evictions: AtomicU32,
    evicted: AtomicBool,
    fail_upload: AtomicBool,
    uploads: AtomicU32,
    unconfirmed: AtomicBool,
    cleanup_failure: AtomicBool,
}

struct Observed(Arc<TestWorker>, Arc<Faults>);

impl Worker for Observed {
    fn call(&self, req: AgentRequest) -> Result<AgentResponse, TransportError> {
        if matches!(req.command, AgentCommand::Launch(_)) {
            if self.1.spawn_failure.swap(false, SeqCst) {
                if let Some(pause) = self
                    .1
                    .pause
                    .lock()
                    .unwrap()
                    .take_if(|p| p.kind == "prewrite")
                {
                    pause.ready.send(()).unwrap();
                    pause.resume.recv().unwrap();
                    return Err(TransportError::NotSent);
                }
                return Err(TransportError::Unreachable);
            }
            if self.1.evictions.load(SeqCst) > 0 {
                self.1.evictions.fetch_sub(1, SeqCst);
                self.1.evicted.store(true, SeqCst);
                return Ok(AgentResponse {
                    worker_now: None,
                    protocol: req.protocol,
                    request_id: req.request_id,
                    reply: AgentReply::Refused(PendingReason::ArtifactMissing),
                });
            }
        }
        let kind = match &req.command {
            AgentCommand::HasArtifact { .. } if self.1.evicted.swap(false, SeqCst) => {
                return Ok(AgentResponse {
                    worker_now: None,
                    protocol: req.protocol,
                    request_id: req.request_id,
                    reply: AgentReply::Artifact { present: false },
                });
            }
            AgentCommand::PutArtifact { .. } => "put",
            AgentCommand::Launch(_) => "launch",
            AgentCommand::Stop { .. } => "stop",
            AgentCommand::Inspect => "inspect",
            AgentCommand::Collect { .. } if self.1.missing.load(SeqCst) => {
                return Ok(AgentResponse {
                    worker_now: None,
                    protocol: req.protocol,
                    request_id: req.request_id,
                    reply: AgentReply::NotFound,
                });
            }
            _ => "",
        };
        match &req.command {
            AgentCommand::PutArtifact { bytes, last, .. } => {
                self.1.chunks.fetch_add(1, SeqCst);
                assert!(bytes.len() <= MAX_CHUNK_BYTES as usize);
                if self.1.fail_upload.swap(false, SeqCst) {
                    return Err(TransportError::Lost);
                }
                if *last {
                    self.1.uploads.fetch_add(1, SeqCst);
                }
            }
            AgentCommand::Collect { attempt, .. } if self.1.cleanup_failure.swap(false, SeqCst) => {
                return Ok(AgentResponse {
                    worker_now: None,
                    protocol: req.protocol,
                    request_id: req.request_id,
                    reply: AgentReply::OutputCleanupFailed {
                        attempt: *attempt,
                        errno: Some(13),
                    },
                });
            }
            _ => (),
        }
        let mut response = self.0.call(req)?;
        let pause = self.1.pause.lock().unwrap().take_if(|p| p.kind == kind);
        if let Some(pause) = pause {
            pause.ready.send(()).unwrap();
            pause.resume.recv().unwrap();
        }
        if self.1.unconfirmed.load(SeqCst) {
            match &mut response.reply {
                AgentReply::Launched { container, .. } => {
                    container.unconfirmed_status = Some("dead".into())
                }
                AgentReply::Inventory(inv) => {
                    for c in &mut inv.containers {
                        c.unconfirmed_status = Some("dead".into());
                    }
                }
                _ => (),
            }
        }
        Ok(response)
    }
}

fn settings() -> OrchestratorSettings {
    OrchestratorSettings {
        controller_id: "test".into(),
        max_queued_per_submitter: 8,
        max_running_per_submitter: 4,
        bypass_limit: 2,
        max_launch_refusals: 1,
    }
}

fn setup() -> (
    tempfile::TempDir,
    Arc<TestWorker>,
    Arc<Faults>,
    Orchestrator,
) {
    let dir = tempfile::tempdir().unwrap();
    let w = worker();
    let faults = Arc::new(Faults::default());
    let observed = Arc::new(Observed(w.clone(), faults.clone())) as Arc<dyn Worker>;
    let q = Orchestrator::open(
        dir.path(),
        settings(),
        [("node".into(), observed)].into(),
        clock(),
    )
    .unwrap()
    .with_retention(0);
    q.add_node(&JobNodeInput {
        name: "node".into(),
        ssh: "local".into(),
        command: None,
    })
    .unwrap();
    (dir, w, faults, q)
}

#[test]
fn upload_failure_precedes_reservation_and_worker_cache_is_reused() {
    let (_dir, w, f, q) = setup();
    let mut request = request("a");
    request.spec.source.mode = SourceMode::Worktree;
    let data = vec![9; MAX_CHUNK_BYTES as usize + 42];
    let hash = format!("{:x}", Sha256::digest(&data));
    request.artifact = Some(SourceArtifact {
        sha256: hash.clone(),
        git_commit: "test".into(),
        dirty: false,
    });
    let first = q.submit(&request).unwrap();
    q.tick().unwrap();
    assert_eq!(
        q.get(first.id).unwrap().job.pending,
        Some(PendingReason::ArtifactMissing)
    );
    let mut chunk = ArtifactChunk {
        sha256: hash,
        offset: 0,
        bytes: data.clone(),
        last: true,
    };
    assert!(q.put_artifact(&chunk).is_err());
    chunk.bytes.truncate(10);
    assert!(q.put_artifact(&chunk).is_err());
    chunk.last = false;
    q.put_artifact(&chunk).unwrap();
    chunk.offset = 11;
    assert!(q.put_artifact(&chunk).is_err());
    chunk.offset = 10;
    chunk.bytes = data[10..100].into();
    q.put_artifact(&chunk).unwrap();
    chunk.offset = 100;
    chunk.last = true;
    chunk.bytes = data[100..].into();
    q.put_artifact(&chunk).unwrap();
    f.fail_upload.store(true, SeqCst);
    q.tick().unwrap();
    let d = q.get(first.id).unwrap();
    assert_eq!(d.job.state, JobState::Queued);
    assert!(d.attempts.is_empty());
    assert_eq!(w.starts(), 0);
    q.tick().unwrap();
    request.idempotency_key = "b".into();
    q.submit(&request).unwrap();
    q.tick().unwrap();
    assert_eq!(w.starts(), 2);
    assert_eq!(f.uploads.load(SeqCst), 1);
}

#[test]
fn unconfirmed_timestamps_keep_the_reservation_but_allow_spare_capacity() {
    let (_dir, w, f, q) = setup();
    let id = q.submit(&request("a")).unwrap().id;
    f.unconfirmed.store(true, SeqCst);
    q.tick().unwrap();
    assert_eq!(q.get(id).unwrap().job.state, JobState::Uncertain);
    let second = q.submit(&request("b")).unwrap();
    w.finish(AttemptId { job: id, number: 1 }, 0);
    q.tick().unwrap();
    let d = q.get(id).unwrap();
    assert_eq!(d.job.state, JobState::Uncertain);
    assert!(d.attempts[0].exit.is_none());
    assert_eq!(q.plan(&request("c")).unwrap().candidates.len(), 1);
    assert_eq!(q.get(second.id).unwrap().attempts.len(), 1);
    assert_eq!(w.starts(), 2);
    assert_eq!(q.nodes().unwrap()[0].reserved.as_ref().unwrap().cpus, 2);
    f.unconfirmed.store(false, SeqCst);
    q.tick().unwrap();
    assert_eq!(q.get(id).unwrap().job.state, JobState::Succeeded);
    assert_eq!(q.get(second.id).unwrap().job.state, JobState::Running);
}

#[test]
fn cleanup_is_durable_retryable_and_removal_never_recycles_job_ids() {
    let (_dir, w, f, q) = setup();
    let id = q.submit(&request("a")).unwrap().id;
    q.tick().unwrap();
    assert!(q.remove(id).is_err());
    let a = AttemptId { job: id, number: 1 };
    w.set_output(a, "a", vec![1, 2, 3]);
    w.finish(a, 0);
    q.tick().unwrap();
    assert_eq!(q.output_manifest(a).unwrap().files.len(), 1);
    let mut query = OutputQuery {
        path: "a".to_string().try_into().unwrap(),
        offset: 1,
        limit: MAX_CHUNK_BYTES + 1,
    };
    assert!(q.read_output(a, &query).is_err());
    query.limit = 1;
    assert_eq!(q.read_output(a, &query).unwrap().bytes, [2]);
    f.cleanup_failure.store(true, SeqCst);
    q.tick().unwrap();
    assert_eq!(
        q.get(id).unwrap().collection,
        Collection::OutputCleanupFailed { errno: Some(13) }
    );
    q.tick().unwrap();
    assert_eq!(q.get(id).unwrap().collection, Collection::Collected);
    assert!(q.output_manifest(a).is_err());
    q.remove(id).unwrap();
    assert!(q.get(id).is_err());
    assert!(q.list().unwrap().is_empty());
    assert!(q.submit(&request("a")).is_err());
    assert!(q.submit(&request("b")).unwrap().id > id);
}

#[cfg(target_os = "linux")]
#[test]
fn host_owns_until_join_and_wakes_on_another_connections_submission() {
    use std::{sync::mpsc, time::Duration};
    struct Probe(Arc<TestWorker>, mpsc::Sender<&'static str>);
    impl Worker for Probe {
        fn call(&self, req: AgentRequest) -> Result<AgentResponse, TransportError> {
            let response = self.0.call(req)?;
            match &response.reply {
                AgentReply::Inventory(_) => self.1.send("inspect").unwrap(),
                AgentReply::Launched { .. } => self.1.send("launch").unwrap(),
                _ => (),
            }
            Ok(response)
        }
    }
    let (dir, w, _, api) = setup();
    let (tx, rx) = mpsc::channel();
    let open = || {
        Orchestrator::open(
            dir.path(),
            OrchestratorSettings {
                controller_id: "test".into(),
                max_queued_per_submitter: 8,
                max_running_per_submitter: 4,
                bypass_limit: 2,
                max_launch_refusals: 1,
            },
            [(
                "node".into(),
                Arc::new(Probe(w.clone(), tx.clone())) as Arc<dyn Worker>,
            )]
            .into(),
            clock(),
        )
        .unwrap()
    };
    let start = || SchedulerHost::start(open(), Duration::from_secs(3600));
    let owner = start().unwrap();
    assert_eq!(rx.recv().unwrap(), "inspect");
    assert!(start().err().unwrap().message.contains("another scheduler"));
    let id = api.submit(&request("a")).unwrap().id;
    assert_eq!(api.list().unwrap().len(), 1);
    while rx.recv().unwrap() != "launch" {}
    drop(owner);
    assert_eq!(api.get(id).unwrap().job.state, JobState::Running);
    let next = start().unwrap();
    assert_eq!(rx.recv().unwrap(), "inspect");
    drop(next);
    assert_eq!(api.get(id).unwrap().job.state, JobState::Running);
    assert_eq!(w.starts(), 1);
    api.tick().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn host_defaults_off_and_rejects_unknown_settings_and_keyless_ssh() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("jobs.toml");
    let load = || LocalJobs::load(dir.path().join("state"), &file);
    assert!(!load().unwrap().enabled());
    std::fs::write(&file, "[orchestrator]\nunknown=1").unwrap();
    assert!(load().is_err());
    std::fs::write(&file, "[orchestrator]\ncontroller_id='test'").unwrap();
    let local = load().unwrap();
    assert!(local.start().is_err());
    let q = local.open().unwrap();
    assert!(
        q.add_node(&JobNodeInput {
            name: "node".into(),
            ssh: "someone@host".into(),
            command: None
        })
        .unwrap_err()
        .message
        .contains("tracti jobs key")
    );
    q.submit(&request("a")).unwrap();
}

#[test]
fn early_remove_cleanup_failure_retries_before_retention() {
    let (_dir, w, f, q) = setup();
    let q = q.with_retention(86400);
    let id = q.submit(&request("a")).unwrap().id;
    q.tick().unwrap();
    w.finish(AttemptId { job: id, number: 1 }, 0);
    q.tick().unwrap();
    q.tick().unwrap();
    assert_eq!(q.get(id).unwrap().collection, Collection::Retained);
    f.cleanup_failure.store(true, SeqCst);
    assert!(q.remove(id).is_err());
    assert_eq!(
        q.get(id).unwrap().collection,
        Collection::OutputCleanupFailed { errno: Some(13) }
    );
    q.tick().unwrap();
    assert_eq!(q.get(id).unwrap().collection, Collection::Collected);
    q.remove(id).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn foreground_follows_then_assumes_ownership_after_another_host_stops() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("jobs.toml");
    std::fs::write(&path, "[orchestrator]\ncontroller_id='test'\nenabled=true").unwrap();
    let local = LocalJobs::load(dir.path().join("state"), &path).unwrap();
    let first = local.start().unwrap();
    let mut follower = local.foreground().unwrap();
    drop(first);
    follower.poll().unwrap();
    assert!(
        local
            .start()
            .err()
            .unwrap()
            .message
            .contains("another scheduler")
    );
    drop(follower);
    drop(local.start().unwrap());
}

struct Pause {
    kind: &'static str,
    ready: std::sync::mpsc::Sender<()>,
    resume: std::sync::mpsc::Receiver<()>,
}

fn pause(
    f: &Faults,
    kind: &'static str,
) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
    let (tx, rx) = std::sync::mpsc::channel();
    let (resume, go) = std::sync::mpsc::channel();
    *f.pause.lock().unwrap() = Some(Pause {
        kind,
        ready: tx,
        resume: go,
    });
    (rx, resume)
}

fn snapshot(q: &Orchestrator, key: &str) -> SubmitJob {
    let mut r = request(key);
    let data = vec![7; MAX_CHUNK_BYTES as usize + 1];
    let sha256 = format!("{:x}", Sha256::digest(&data));
    r.spec.source.mode = SourceMode::Worktree;
    r.artifact = Some(SourceArtifact {
        sha256: sha256.clone(),
        git_commit: "test".into(),
        dirty: false,
    });
    for (i, chunk) in data.chunks(MAX_CHUNK_BYTES as usize).enumerate() {
        q.put_artifact(&ArtifactChunk {
            sha256: sha256.clone(),
            offset: i as u64 * u64::from(MAX_CHUNK_BYTES),
            bytes: chunk.into(),
            last: i == 1,
        })
        .unwrap();
    }
    r
}

#[test]
fn snapshot_uses_the_first_worker_that_staged_it() {
    let dir = tempfile::tempdir().unwrap();
    let a = worker();
    let b = worker();
    let faults = Arc::new(Faults::default());
    faults.fail_upload.store(true, SeqCst);
    let q = Orchestrator::open(
        dir.path(),
        settings(),
        [
            (
                "a".into(),
                Arc::new(Observed(a.clone(), faults.clone())) as Arc<dyn Worker>,
            ),
            ("b".into(), b.clone() as Arc<dyn Worker>),
        ]
        .into(),
        clock(),
    )
    .unwrap();
    for name in ["a", "b"] {
        q.add_node(&JobNodeInput {
            name: name.into(),
            ssh: format!("user@{name}"),
            command: None,
        })
        .unwrap();
    }
    let id = q.submit(&snapshot(&q, "source")).unwrap().id;
    q.tick().unwrap();
    assert_eq!(faults.chunks.load(SeqCst), 1);
    assert_eq!((a.starts(), b.starts()), (0, 1));
    assert_eq!(q.get(id).unwrap().attempts[0].node, "b");
}

#[test]
fn only_staged_snapshots_earn_protection_while_reservations_drain() {
    for fail in [false, true] {
        let (_dir, _w, f, q) = setup();
        q.submit(&request("holder")).unwrap();
        q.tick().unwrap();
        let mut big = snapshot(&q, "big");
        big.spec.resources.cpus = 4;
        let id = q.submit(&big).unwrap().id;
        f.fail_upload.store(fail, SeqCst);
        q.submit(&request("small")).unwrap();
        q.tick().unwrap();
        assert_eq!(q.get(id).unwrap().job.bypasses, u32::from(!fail));
    }
}

#[test]
fn a_ready_snapshot_keeps_its_turn_but_failed_staging_never_blocks_other_jobs() {
    let (_dir, w, f, q) = setup();
    let full = |mut r: SubmitJob| {
        r.spec.resources.cpus = 4;
        r
    };
    let first = q.submit(&full(request("first"))).unwrap().id;
    q.tick().unwrap();
    let second = q.submit(&full(snapshot(&q, "second"))).unwrap().id;
    let third = q.submit(&full(request("third"))).unwrap().id;
    w.finish(
        AttemptId {
            job: first,
            number: 1,
        },
        0,
    );
    q.tick().unwrap();
    assert_eq!(q.get(second).unwrap().job.state, JobState::Running);
    w.finish(
        AttemptId {
            job: second,
            number: 1,
        },
        0,
    );
    q.tick().unwrap();
    assert_eq!(q.get(third).unwrap().job.state, JobState::Running);
    let mut missing = full(snapshot(&q, "missing"));
    missing.artifact.as_mut().unwrap().sha256 = "a".repeat(64);
    let blocked = q.submit(&missing).unwrap().id;
    let mut active = third;
    for i in 1..=3 {
        let later = q.submit(&full(request(&format!("later{i}")))).unwrap().id;
        w.finish(
            AttemptId {
                job: active,
                number: 1,
            },
            0,
        );
        q.tick().unwrap();
        let job = q.get(blocked).unwrap().job;
        assert_eq!(job.pending, Some(PendingReason::ArtifactMissing));
        assert_eq!(job.bypasses, 0);
        assert_eq!(q.get(later).unwrap().job.state, JobState::Running);
        active = later;
    }
    assert_eq!(f.uploads.load(SeqCst), 1);
}

#[test]
fn a_concurrent_removal_cannot_publish_a_spurious_inventory_conflict() {
    let (_dir, w, f, q) = setup();
    let q = q.with_retention(3600);
    let id = q.submit(&request("retired")).unwrap().id;
    let other = q.submit(&request("other")).unwrap().id;
    q.tick().unwrap();
    w.finish(AttemptId { job: id, number: 1 }, 0);
    q.tick().unwrap();
    let (rx, tx) = pause(&f, "inspect");
    std::thread::scope(|scope| {
        let tick = scope.spawn(|| q.tick());
        rx.recv().unwrap();
        q.remove(id).unwrap();
        tx.send(()).unwrap();
        tick.join().unwrap().unwrap();
    });
    assert_eq!(q.get(other).unwrap().job.state, JobState::Running);
    assert_eq!(q.nodes().unwrap()[0].blocked, None);
}

#[test]
fn not_found_cannot_acknowledge_cleanup() {
    let (_dir, w, f, q) = setup();
    let id = q.submit(&request("cleanup")).unwrap().id;
    q.tick().unwrap();
    w.finish(AttemptId { job: id, number: 1 }, 0);
    q.tick().unwrap();
    f.missing.store(true, SeqCst);
    assert!(q.remove(id).is_err());
    assert_eq!(q.get(id).unwrap().collection, Collection::Retained);
}

#[cfg(target_os = "linux")]
#[test]
fn shutdown_stops_between_chunks_and_releases_only_unsent_dispatches() {
    for kind in ["put", "launch"] {
        let (dir, w, f, q) = setup();
        let first = if kind == "put" {
            snapshot(&q, "a")
        } else {
            request("a")
        };
        let id = q.submit(&first).unwrap().id;
        let second = q.submit(&request("b")).unwrap().id;
        let (rx, tx) = pause(&f, kind);
        let host = SchedulerHost::start(q, std::time::Duration::from_secs(3600)).unwrap();
        rx.recv().unwrap();
        host.request_stop();
        tx.send(()).unwrap();
        drop(host);
        let api = Orchestrator::open(
            dir.path(),
            OrchestratorSettings {
                controller_id: "test".into(),
                max_queued_per_submitter: 8,
                max_running_per_submitter: 4,
                bypass_limit: 2,
                max_launch_refusals: 1,
            },
            Default::default(),
            clock(),
        )
        .unwrap();
        let other = api.get(second).unwrap();
        assert_eq!(other.job.state, JobState::Queued);
        if kind == "put" {
            assert!(other.attempts.is_empty());
            assert!(api.get(id).unwrap().attempts.is_empty());
            assert_eq!(f.chunks.load(SeqCst), 1);
            assert_eq!(w.starts(), 0);
        } else {
            assert_eq!(other.attempts[0].state, AttemptState::NotSent);
            assert_eq!(api.get(id).unwrap().job.state, JobState::Running);
            assert_eq!(w.starts(), 1);
        }
    }
}

#[test]
fn identical_interleaved_chunks_and_archive_retention() {
    use std::fs::{File, read};
    let (dir, _w, _, q) = setup();
    let q = q.with_retention(3600);
    let data = b"123456789";
    let hash = format!("{:x}", Sha256::digest(data));
    let chunk = |start: usize, end: usize| ArtifactChunk {
        sha256: hash.clone(),
        offset: start as u64,
        bytes: data[start..end].into(),
        last: end == data.len(),
    };
    for (start, end) in [(0, 3), (3, 6), (0, 3), (3, 6), (3, 6), (6, 9), (6, 9)] {
        q.put_artifact(&chunk(start, end)).unwrap();
    }
    let snap = dir.path().join("snapshots");
    let archive = snap.join(&hash);
    assert_eq!(read(&archive).unwrap(), data);
    let mut partial = chunk(0, 3);
    partial.sha256 = "a".repeat(64);
    q.put_artifact(&partial).unwrap();
    let pending = snap.join(format!("{}.part", partial.sha256));
    let protected = snapshot(&q, "protected");
    let retained = snap.join(&protected.artifact.as_ref().unwrap().sha256);
    q.submit(&protected).unwrap();
    let age = |secs: u64| {
        for path in [&archive, &pending, &retained] {
            File::open(path)
                .unwrap()
                .set_modified(
                    std::time::SystemTime::from(clock()()) - std::time::Duration::from_secs(secs),
                )
                .unwrap();
        }
    };
    age(3599);
    q.tick().unwrap();
    assert!(pending.exists() && archive.exists() && retained.exists());
    age(3600);
    q.tick().unwrap();
    assert!(!pending.exists() && !archive.exists() && retained.exists());
}

#[test]
fn removal_during_committed_batch_skips_the_retired_job_and_dispatches_the_rest() {
    for removed in [0, 1] {
        let (_dir, w, f, q) = setup();
        let ids = ["a", "b", "c"].map(|key| q.submit(&request(key)).unwrap().id);
        let (rx, tx) = pause(&f, "launch");
        std::thread::scope(|scope| {
            let tick = scope.spawn(|| q.tick());
            rx.recv().unwrap();
            assert_eq!(q.get(ids[2]).unwrap().job.state, JobState::Dispatching);
            assert_eq!(q.cancel(ids[removed]).unwrap().state, JobState::Cancelled);
            q.remove(ids[removed]).unwrap();
            tx.send(()).unwrap();
            tick.join().unwrap().unwrap();
        });
        q.tick().unwrap();
        assert_eq!(q.get(ids[2]).unwrap().job.state, JobState::Running);
        assert_eq!(w.starts(), if removed == 0 { 3 } else { 2 });
        assert!(q.nodes().unwrap()[0].blocked.is_none());
    }
}

#[test]
fn batch_error_durably_releases_only_the_unsent_tail() {
    for block_cleanup in [false, true] {
        let (dir, w, f, q) = setup();
        let ids = ["a", "b", "c"].map(|key| q.submit(&request(key)).unwrap().id);
        let (rx, tx) = pause(&f, "launch");
        let db = rusqlite::Connection::open(dir.path().join("jobs.db")).unwrap();
        std::thread::scope(|scope| {
            let tick = scope.spawn(|| q.tick());
            rx.recv().unwrap();
            db.execute_batch(&format!("CREATE TRIGGER fail_reply BEFORE UPDATE ON jobs WHEN NEW.id=1 OR {} BEGIN SELECT RAISE(FAIL,'synthetic reply error'); END;",i32::from(block_cleanup))).unwrap();
            tx.send(()).unwrap();
            assert!(tick.join().unwrap().is_err());
        });
        db.execute_batch("DROP TRIGGER fail_reply").unwrap();
        assert_eq!(q.get(ids[0]).unwrap().job.state, JobState::Dispatching);
        if !block_cleanup {
            for id in &ids[1..] {
                let d = q.get(*id).unwrap();
                assert_eq!(d.job.state, JobState::Queued);
                assert_eq!(d.attempts[0].state, AttemptState::NotSent);
            }
        }
        q.tick().unwrap();
        for id in &ids[1..] {
            assert_eq!(q.get(*id).unwrap().attempts[0].state, AttemptState::NotSent);
        }
        assert_eq!(w.starts(), 3);
        assert!(
            q.list()
                .unwrap()
                .iter()
                .all(|j| j.state == JobState::Running)
        );
    }
}

#[test]
fn spawn_failure_requeues_a_provably_unsent_launch() {
    let (_dir, w, f, q) = setup();
    let id = q.submit(&request("a")).unwrap().id;
    f.spawn_failure.store(true, SeqCst);
    q.tick().unwrap();
    let d = q.get(id).unwrap();
    assert_eq!(d.attempts[0].state, AttemptState::NotSent);
    assert_eq!(d.job.state, JobState::Queued);
    q.tick().unwrap();
    assert_eq!(q.get(id).unwrap().job.state, JobState::Running);
    assert_eq!(w.starts(), 1);
}

#[test]
fn a_missing_snapshot_defers_only_the_remaining_launches_that_need_it() {
    let (_dir, w, f, q) = setup();
    let mut source = snapshot(&q, "first");
    let first = q.submit(&source).unwrap().id;
    source.idempotency_key = "second".into();
    let second = q.submit(&source).unwrap().id;
    let image = q.submit(&request("image")).unwrap().id;
    f.evictions.store(1, SeqCst);
    q.tick().unwrap();

    let missing = Some(PendingReason::ArtifactMissing);
    assert_eq!(q.get(first).unwrap().attempts[0].refusal, missing);
    let deferred = q.get(second).unwrap();
    assert_eq!(deferred.job.state, JobState::Queued);
    assert_eq!(deferred.job.pending, missing);
    assert_eq!(deferred.attempts[0].state, AttemptState::NotSent);
    assert_eq!(deferred.attempts[0].refusal, None);
    assert_eq!(q.get(image).unwrap().job.state, JobState::Running);
    assert_eq!(w.starts(), 1);

    q.tick().unwrap();
    assert_eq!(f.uploads.load(SeqCst), 2);
    assert_eq!(q.get(second).unwrap().job.state, JobState::Running);
    assert_eq!(w.starts(), 3);
}

#[test]
fn zero_retention_preserves_publication_and_retries_evicted_artifacts_to_the_bound() {
    for misses in [1, 2] {
        let (dir, w, f, q) = setup();
        let r = snapshot(&q, "a");
        q.tick().unwrap();
        assert!(
            dir.path()
                .join("snapshots")
                .join(&r.artifact.as_ref().unwrap().sha256)
                .is_file()
        );
        let id = q.submit(&r).unwrap().id;
        f.evictions.store(misses, SeqCst);
        q.tick().unwrap();
        assert_eq!(q.get(id).unwrap().job.state, JobState::Queued);
        q.tick().unwrap();
        let d = q.get(id).unwrap();
        assert_eq!(d.attempts.len(), 2);
        assert_eq!(d.attempts[0].refusal, Some(PendingReason::ArtifactMissing));
        assert_eq!(
            d.job.state,
            if misses == 1 {
                JobState::Running
            } else {
                JobState::Failed
            }
        );
        assert_eq!(f.uploads.load(SeqCst), 2);
        assert_eq!(w.starts(), usize::from(misses == 1));
    }
}

#[test]
fn failed_requeue_after_spawn_failure_preserves_non_delivery() {
    let (dir, w, f, q) = setup();
    let ids = ["a", "b"].map(|key| q.submit(&request(key)).unwrap().id);
    let db = rusqlite::Connection::open(dir.path().join("jobs.db")).unwrap();
    db.execute_batch("CREATE TRIGGER fail_requeue BEFORE UPDATE ON jobs WHEN OLD.state LIKE '%dispatching%' AND NEW.state LIKE '%queued%' BEGIN SELECT RAISE(FAIL,'synthetic requeue error'); END;").unwrap();
    f.spawn_failure.store(true, SeqCst);
    assert!(q.tick().is_err());
    assert_eq!(w.starts(), 0);
    db.execute_batch("DROP TRIGGER fail_requeue").unwrap();
    q.tick().unwrap();
    for id in ids {
        let d = q.get(id).unwrap();
        assert_eq!(d.attempts[0].state, AttemptState::NotSent);
        assert_eq!(d.job.state, JobState::Running);
    }
    assert_eq!(w.starts(), 2);
}

#[test]
fn archive_reuse_requires_current_screening_and_the_spool_lock() {
    let (dir, _, _, q) = setup();
    let request = snapshot(&q, "old");
    let digest = &request.artifact.as_ref().unwrap().sha256;
    let last = ArtifactChunk {
        sha256: digest.clone(),
        offset: u64::from(MAX_CHUNK_BYTES),
        bytes: vec![7],
        last: true,
    };
    assert!(q.put_screened(&last, &|_| false).is_err());
    assert!(q.submit_screened(&request, &|_| false).is_err());
    assert!(q.list().unwrap().is_empty());
    let guard = std::fs::File::open(dir.path().join("snapshots")).unwrap();
    guard.lock().unwrap();
    assert!(
        q.submit_screened(&request, &|_| true)
            .unwrap_err()
            .message
            .contains("busy")
    );
    drop(guard);
    q.submit_screened(&request, &|_| true).unwrap();
    let mut next = request;
    next.idempotency_key = "new".into();
    assert!(q.submit_screened(&next, &|_| false).is_err());
    assert_eq!(q.list().unwrap().len(), 1);
}

#[test]
fn maintenance_discards_stop_after_enrollment_changes() {
    let (dir, _, f, q) = setup();
    let q = q.serving();
    let id = q.submit(&request("active")).unwrap().id;
    q.tick().unwrap();
    assert_eq!(q.cancel(id).unwrap().state, JobState::CancelRequested);
    let (rx, tx) = pause(&f, "stop");
    std::thread::scope(|scope| {
        let tick = scope.spawn(|| q.tick());
        rx.recv().unwrap();
        // Simulate identical re-enrollment just before the reply commits.
        rusqlite::Connection::open(dir.path().join("jobs.db"))
            .unwrap()
            .execute("UPDATE nodes SET generation=generation+1", [])
            .unwrap();
        tx.send(()).unwrap();
        assert!(tick.join().unwrap().is_err());
    });
    assert_eq!(q.get(id).unwrap().job.state, JobState::CancelRequested);
    q.tick().unwrap();
    assert_eq!(q.get(id).unwrap().job.state, JobState::Cancelled);
}

#[test]
fn cancellation_consumes_an_unsent_reservation_before_batch_delivery() {
    let (_dir, w, f, q) = setup();
    let q = q.serving();
    let first = q.submit(&request("first")).unwrap().id;
    let second = q.submit(&request("second")).unwrap().id;
    let (rx, tx) = pause(&f, "launch");
    std::thread::scope(|scope| {
        let tick = scope.spawn(|| q.tick());
        rx.recv().unwrap();
        w.set_online(false);
        let sent = q.cancel(first).unwrap();
        let unsent = q.cancel(second).unwrap();
        let reserved = q.nodes().unwrap()[0].reserved.clone().unwrap();
        tx.send(()).unwrap();
        tick.join().unwrap().unwrap();
        assert_eq!(sent.state, JobState::CancelRequested);
        assert_eq!(unsent.state, JobState::Cancelled);
        assert_eq!(reserved.cpus, 1);
    });
    q.tick().unwrap();
    assert_eq!(q.get(first).unwrap().job.state, JobState::CancelRequested);
    assert_eq!(
        q.get(second).unwrap().attempts[0].state,
        AttemptState::NotSent
    );
    q.remove(second).unwrap();
    let stats = q.stats(&JobStatsQuery::default()).unwrap();
    assert_eq!(
        stats.nodes["node"].attempts.get(&AttemptState::NotSent),
        Some(&1)
    );
    assert!(q.get(second).is_err());
    assert_eq!(w.starts(), 1);
}

#[test]
fn restored_unsent_proof_completes_pending_cancellation_on_restart() {
    for state in [AttemptState::CancelRequested, AttemptState::Uncertain] {
        let (dir, w, f, q) = setup();
        let id = q.submit(&request("cancel")).unwrap().id;
        let db = rusqlite::Connection::open(dir.path().join("jobs.db")).unwrap();
        db.execute_batch("CREATE TRIGGER fail_requeue BEFORE UPDATE ON jobs WHEN NEW.state LIKE '%queued%' BEGIN SELECT RAISE(FAIL,'synthetic requeue error'); END;").unwrap();
        f.spawn_failure.store(true, SeqCst);
        assert!(q.tick().is_err());
        assert_eq!(w.starts(), 0);
        drop(q);
        // A cancellation committed before a proven pre-write failure restored
        // its marker, then the scheduler crashed before batch cleanup.
        db.execute_batch(
            r#"DROP TRIGGER fail_requeue;
        UPDATE jobs SET state='"cancel_requested"';"#,
        )
        .unwrap();
        // A concurrent local Stop might already have lost its reply.
        db.execute(
            "UPDATE attempts SET state=?",
            [serde_json::to_string(&state).unwrap()],
        )
        .unwrap();
        w.set_online(false);
        let q = Orchestrator::open(
            dir.path(),
            settings(),
            [("node".into(), w as Arc<dyn Worker>)].into(),
            clock(),
        )
        .unwrap();
        q.tick().unwrap();
        let d = q.get(id).unwrap();
        assert_eq!(d.job.state, JobState::Cancelled);
        assert_eq!(d.attempts[0].state, AttemptState::NotSent);
        assert_eq!(q.nodes().unwrap()[0].reserved.as_ref().unwrap().cpus, 0);
    }
}

#[test]
fn cancellation_after_claim_uses_prewrite_proof_even_if_the_worker_stays_offline() {
    let (dir, w, faults, q) = setup();
    let open = || {
        Orchestrator::open(
            dir.path(),
            settings(),
            [("node".into(), w.clone() as Arc<dyn Worker>)].into(),
            clock(),
        )
        .unwrap()
    };
    let api = open().serving();
    let id = api.submit(&request("prewrite")).unwrap().id;
    faults.spawn_failure.store(true, SeqCst);
    let (ready, resume) = pause(&faults, "prewrite");
    std::thread::scope(|scope| {
        let tick = scope.spawn(|| q.tick());
        ready.recv().unwrap();
        w.set_online(false);
        let intent = api.cancel(id);
        resume.send(()).unwrap();
        assert_eq!(intent.unwrap().state, JobState::CancelRequested);
        tick.join().unwrap().unwrap();
    });
    drop(q);
    let q = open();
    q.tick().unwrap();
    let d = api.get(id).unwrap();
    assert_eq!(w.starts(), 0);
    assert_eq!(d.job.state, JobState::Cancelled);
    assert_eq!(d.attempts[0].state, AttemptState::NotSent);
    assert_eq!(q.nodes().unwrap()[0].reserved.as_ref().unwrap().cpus, 0);
}
