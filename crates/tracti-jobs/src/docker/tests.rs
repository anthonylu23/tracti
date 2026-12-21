//! The phase 1 CPU contract suite with a real journal and Docker driver.
//! Inject only the clock-independent host sample, transport interruptions
//! and synthetic Docker events. Never substitute any worker replies.
use super::DockerWorker;
use crate::{Clock, LaunchFault, TransportError, Worker, parse_yaml};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
};
use tempfile::TempDir;
use tracti_model::jobs::*;

#[path = "../../tests/common/mod.rs"]
mod common;

// The test harness runs unrelated queues in one process. Between fork
// and exec a sibling's subprocess can transiently hold a duplicate of
// *this* queue's scheduler file description, even with CLOEXEC. Exclude
// that interval from explicit handle drops. Calls still run in parallel,
// and a new owner must still acquire the lock on its very first tick.
static SUBPROCESSES: std::sync::RwLock<()> = std::sync::RwLock::new(());

mod queue {
    fn drop_queue(q: crate::Orchestrator) {
        let _guard = super::SUBPROCESSES.write().unwrap();
        drop(q);
    }

    use super::{TestWorker, common::*};
    use crate as tracti_jobs;
    include!("../../tests/common/queue.rs");
}
mod worker {
    use super::{TestWorker, common::*};
    use crate as tracti_jobs;
    include!("../../tests/common/worker.rs");
}

struct TestWorker {
    dir: TempDir,
    worker: DockerWorker,
    evidence: Arc<Mutex<AdmissionEvidence>>,
    online: AtomicBool,
    lose_stop: AtomicBool,
    fault: Mutex<Option<LaunchFault>>,
    delayed: Mutex<Option<AgentRequest>>,
}

impl TestWorker {
    fn new(policy: WorkerPolicy, live: AdmissionEvidence, _: Clock) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("state");
        let config = dir.path().join("jobs.toml");
        fs::write(
            &config,
            toml::to_string(&std::collections::BTreeMap::from([("worker", policy)])).unwrap(),
        )
        .unwrap();
        let docker = dir.path().join("docker");
        fs::write(&docker, include_str!("../../tests/common/docker.py")).unwrap();
        fs::set_permissions(&docker, fs::Permissions::from_mode(0o700)).unwrap();
        let evidence = Arc::new(Mutex::new(live));
        let sample = evidence.clone();
        let worker = DockerWorker {
            root,
            config,
            docker: docker.into(),
            sample: Box::new(move |_| sample.lock().unwrap().clone()),
        };
        worker.lock().unwrap();
        let store = worker.root.join("secrets.toml");
        fs::write(&store, "HF_TOKEN = 'private-test-value'").unwrap();
        fs::set_permissions(store, fs::Permissions::from_mode(0o600)).unwrap();
        Self {
            dir,
            worker,
            evidence,
            online: true.into(),
            lose_stop: false.into(),
            fault: Mutex::default(),
            delayed: Mutex::default(),
        }
    }

    fn worker_id(&self) -> String {
        self.worker.lock().unwrap().journal.worker_id
    }

    fn set_enabled(&self, enabled: bool) {
        let mut policy = self.worker.lock().unwrap().policy;
        policy.enabled = enabled;
        fs::write(
            &self.worker.config,
            toml::to_string(&std::collections::BTreeMap::from([("worker", policy)])).unwrap(),
        )
        .unwrap();
    }

    fn set_evidence(&self, evidence: AdmissionEvidence) {
        *self.evidence.lock().unwrap() = evidence;
    }

    fn next_launch(&self, fault: LaunchFault) {
        *self.fault.lock().unwrap() = Some(fault);
    }

    fn deliver_delayed(&self) -> Option<AgentReply> {
        let req = self.delayed.lock().unwrap().take()?;
        let _guard = SUBPROCESSES.read().unwrap();
        Some(self.worker.call(req).unwrap().reply)
    }

    fn set_online(&self, online: bool) {
        self.online.store(online, SeqCst);
    }

    fn lose_next_stop_reply(&self) {
        self.lose_stop.store(true, SeqCst);
    }

    fn container(&self, id: AttemptId) -> PathBuf {
        self.dir
            .path()
            .join(format!("{:056x}{:08x}.container", id.job.0, id.number))
    }

    fn finish(&self, id: AttemptId, code: i32) {
        let path = self.container(id);
        let mut data: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        data[3]["Status"] = "exited".into();
        data[3]["ExitCode"] = code.into();
        data[3]["FinishedAt"] = "2026-12-20T00:00:01Z".into();
        fs::write(path, serde_json::to_vec(&data).unwrap()).unwrap();
    }

    fn vanish(&self, id: AttemptId) {
        fs::remove_file(self.container(id)).unwrap();
    }

    fn set_logs(&self, id: AttemptId, data: Vec<u8>) {
        fs::write(self.container(id).with_extension("log"), data).unwrap();
    }

    fn set_output(&self, id: AttemptId, name: &str, data: Vec<u8>) {
        let path = self
            .worker
            .root
            .join(format!("outputs/{}/{name}", id.job.0));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    fn starts(&self) -> usize {
        fs::read_to_string(self.dir.path().join("starts"))
            .unwrap_or_default()
            .lines()
            .count()
    }
}

impl Worker for TestWorker {
    fn call(&self, req: AgentRequest) -> Result<AgentResponse, TransportError> {
        if !self.online.load(SeqCst) {
            return Err(TransportError::Unreachable);
        }
        let mut lose = matches!(
            req.command,
            AgentCommand::Stop { .. } | AgentCommand::Fence { .. }
        ) && self.lose_stop.swap(false, SeqCst);
        let mut fault = String::new();
        if matches!(req.command, AgentCommand::Launch(_)) {
            match self.fault.lock().unwrap().take() {
                Some(LaunchFault::Delay) => {
                    *self.delayed.lock().unwrap() = Some(req);
                    return Err(TransportError::Lost);
                }
                Some(LaunchFault::LoseBefore) => return Err(TransportError::Lost),
                Some(LaunchFault::LoseAfterCreate) => fault = "lost-create".into(),
                Some(LaunchFault::FastExit(code)) => fault = format!("exit:{code}"),
                Some(LaunchFault::LoseAfter) => lose = true,
                None => {}
            }
        }
        let path = self.dir.path().join("fault");
        if !fault.is_empty() {
            fs::write(&path, &fault).unwrap();
        }
        let _guard = SUBPROCESSES.read().unwrap();
        let reply = self.worker.call(req);
        if !fault.is_empty() {
            fs::remove_file(path).unwrap();
        }
        if lose {
            Err(TransportError::Lost)
        } else {
            reply
        }
    }
}
