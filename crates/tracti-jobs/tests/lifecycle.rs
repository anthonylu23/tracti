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
    fail_upload: AtomicBool,
    uploads: AtomicU32,
    unconfirmed: AtomicBool,
    cleanup_failure: AtomicBool,
}

struct Observed(Arc<TestWorker>, Arc<Faults>);

impl Worker for Observed {
    fn call(&self, req: AgentRequest) -> Result<AgentResponse, TransportError> {
        match &req.command {
            AgentCommand::PutArtifact { bytes, last, .. } => {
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
        OrchestratorSettings {
            controller_id: "test".into(),
            max_queued_per_submitter: 8,
            max_running_per_submitter: 4,
            bypass_limit: 2,
            max_launch_refusals: 1,
        },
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
fn unconfirmed_even_with_timestamps_blocks_node_until_reconciled() {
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
    assert!(q.plan(&request("c")).unwrap().candidates.is_empty());
    assert_eq!(
        q.get(second.id).unwrap().job.pending,
        Some(PendingReason::InventoryConflict)
    );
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
fn host_defaults_off_and_unknown_keys_and_remote_routes_are_rejected() {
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
        .contains("phase 3")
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
