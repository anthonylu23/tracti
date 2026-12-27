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

mod queue {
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
            snapshot_delay: std::time::Duration::ZERO,
            root,
            config,
            docker: docker.into(),
            getent: "/usr/bin/getent".into(),
            resident: Box::new(super::evidence::resident),
            devices: |_| vec![],
            log_window: None,
            sample: Box::new(move |_| Ok(sample.lock().unwrap().clone())),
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

fn dispatch(w: &TestWorker, command: AgentCommand) -> Result<AgentReply, TransportError> {
    w.call(AgentRequest {
        protocol: JOBS_AGENT_PROTOCOL,
        controller_id: "owner".into(),
        worker_id: Some(w.worker_id()),
        request_id: 1,
        command,
    })
    .map(|r| r.reply)
}

fn launch(job: u64, req: SubmitJob) -> AgentCommand {
    AgentCommand::Launch(Box::new(Launch {
        attempt: AttemptId {
            job: JobId(job),
            number: 1,
        },
        reservation: Reservation {
            cpus: req.spec.resources.cpus,
            memory: req.spec.resources.memory,
            devices: vec![],
        },
        resolved: crate::resolve(&req).unwrap(),
    }))
}

#[test]
fn job_snapshot_tracks_runs_and_late_creates_across_attempts() {
    let w = common::worker();
    let before = w.worker.lock().unwrap().journal;
    let mut after = w.worker.lock().unwrap().journal;
    let job = JobId(1);
    let name = AttemptId { job, number: 2 }.container_name();
    after.runs.insert(name.clone(), super::Run::default());
    assert!(!before.same_job(&after, job));
    assert!(before.same_read_sources(&after, job));
    assert!(before.same_job(&after, JobId(10)));
    after.runs.clear();
    after.late_creates.insert(name);
    assert!(!before.same_job(&after, job));
    assert!(before.same_job(&after, JobId(10)));
}

// The Docker stand-in fences five other attempts per listing for five
// listings. Check the new fences survive the operation's own journal writes.
fn during_unrelated_writes(w: &TestWorker, command: AgentCommand, batches: usize) -> AgentReply {
    fs::write(w.dir.path().join("fault"), "journal-churn").unwrap();
    let reply = dispatch(w, command).unwrap();
    let journal = w.worker.lock().unwrap().journal;
    assert_eq!(journal.attempts.len(), 1 + 5 * batches);
    for i in 2..2 + 5 * batches {
        assert!(matches!(
            journal.attempts[&format!("tracti-1-a{i}")],
            super::Record::Fenced
        ));
    }
    reply
}

// Run a competing worker synchronously between inventory and relock.
// Advance only the retry clock, so the first sample costs 31 seconds.
fn slow_worker(write: impl Fn(&DockerWorker, usize) + Send + Sync + 'static) -> TestWorker {
    let mut w = Arc::try_unwrap(common::worker()).ok().unwrap();
    dispatch(&w, AgentCommand::Enroll).unwrap();
    let mut other = DockerWorker::new(w.worker.root.clone(), w.worker.config.clone());
    other.docker = w.worker.docker.clone();
    other.devices = |_| vec![];
    let count = std::sync::atomic::AtomicUsize::new(0);
    let live = w.evidence.clone();
    w.worker.snapshot_delay = std::time::Duration::from_secs(31);
    w.worker.sample = Box::new(move |_| {
        write(&other, count.fetch_add(1, SeqCst) + 1);
        Ok(live.lock().unwrap().clone())
    });
    w
}

fn write_fence(worker: &DockerWorker, job: u64) {
    let attempt = AttemptId {
        job: JobId(job),
        number: 1,
    };
    worker
        .lock()
        .unwrap()
        .record(attempt, super::Record::Fenced)
        .unwrap();
}

fn start_competing_launch(worker: &DockerWorker, cmd: AgentCommand) {
    let deadline = std::time::Instant::now() + crate::process::budget(&cmd);
    assert!(matches!(
        worker.lock().unwrap().execute(cmd, deadline),
        Ok(AgentReply::Launched { .. })
    ));
}

#[test]
fn slow_first_sample_retries_after_one_unrelated_write() {
    for cmd in [AgentCommand::Inspect, launch(10, common::request("launch"))] {
        let w = slow_worker(|worker, n| {
            if n == 1 {
                write_fence(worker, 1);
            }
        });
        let reply = dispatch(&w, cmd.clone());
        assert!(
            matches!(
                (&cmd, &reply),
                (AgentCommand::Inspect, Ok(AgentReply::Inventory(_)))
                    | (AgentCommand::Launch(_), Ok(AgentReply::Launched { .. }))
            ),
            "{reply:?}"
        );
        let calls = fs::read_to_string(w.dir.path().join("calls")).unwrap();
        assert_eq!(calls.matches("\"info\"").count(), 2);
        assert!(matches!(
            w.worker.lock().unwrap().journal.attempts["tracti-1-a1"],
            super::Record::Fenced
        ));
    }
}

#[test]
fn slow_launch_rechecks_capacity_taken_during_the_first_sample() {
    let w = slow_worker(|worker, n| {
        if n == 1 {
            let mut req = common::request("holder");
            req.spec.resources.cpus = 4;
            start_competing_launch(worker, launch(1, req));
        }
    });
    assert_eq!(
        dispatch(&w, launch(10, common::request("waiting"))),
        Ok(AgentReply::Refused(PendingReason::CpuPool))
    );
    assert_eq!(w.starts(), 1);
}

#[test]
fn unstable_launch_fences_before_a_retryable_refusal() {
    for full in [false, true] {
        let w = slow_worker(move |worker, n| {
            write_fence(worker, n as u64);
            if full && n == 2 {
                fs::write(worker.root.join("full"), []).unwrap();
            }
        });
        let cmd = launch(10, common::request("waiting"));
        let reply = dispatch(&w, cmd.clone());
        let journal = w.worker.lock().unwrap().journal;
        assert!(journal.attempts.contains_key("tracti-2-a1"));
        assert!(!journal.attempts.contains_key("tracti-3-a1"));
        if full {
            assert_eq!(reply, Err(TransportError::Lost));
            assert!(!journal.attempts.contains_key("tracti-10-a1"));
        } else {
            assert_eq!(reply, Ok(AgentReply::Refused(PendingReason::Pressured)));
            assert!(matches!(
                journal.attempts["tracti-10-a1"],
                super::Record::Fenced
            ));
            assert_eq!(dispatch(&w, cmd), Ok(super::CONFLICT));
        }
        let calls = fs::read_to_string(w.dir.path().join("calls")).unwrap();
        assert!(!calls.contains("\"create\""));
        assert_eq!(w.starts(), 0);
    }
}

#[test]
fn unstable_launch_preserves_a_competing_acceptance() {
    let cmd = launch(10, common::request("same"));
    let concurrent = cmd.clone();
    let w = slow_worker(move |worker, n| match n {
        1 => write_fence(worker, 1),
        2 => start_competing_launch(worker, concurrent.clone()),
        _ => (),
    });
    assert_eq!(dispatch(&w, cmd.clone()), Ok(super::CONFLICT));
    assert!(matches!(
        w.worker.lock().unwrap().journal.attempts["tracti-10-a1"],
        super::Record::Accepted { .. }
    ));
    assert!(matches!(dispatch(&w, cmd), Ok(AgentReply::Launched { .. })));
    assert_eq!(w.starts(), 1);
}

#[test]
fn launch_retries_until_unrelated_writes_settle() {
    let w = common::worker();
    dispatch(&w, AgentCommand::Enroll).unwrap();
    let cmd = launch(10, common::request("launch"));
    let AgentReply::Launched { container, .. } = during_unrelated_writes(&w, cmd, 5) else {
        panic!("launch refused");
    };
    assert!(w.container(container.attempt).exists());
    assert_eq!(w.starts(), 1);
    assert!(matches!(dispatch(&w, AgentCommand::Inspect),
        Ok(AgentReply::Inventory(i)) if i.containers == [container]));
}

#[test]
fn stop_ignores_unrelated_writes() {
    let w = common::worker();
    dispatch(&w, AgentCommand::Enroll).unwrap();
    let AgentReply::Launched { container, .. } =
        dispatch(&w, launch(10, common::request("stop"))).unwrap()
    else {
        panic!()
    };
    let stop = AgentCommand::Stop {
        attempt: container.attempt,
        digest: container.digest,
        grace_period: 0,
    };
    assert!(matches!(
        during_unrelated_writes(&w, stop, 1),
        AgentReply::Stopped { attempt, exit: Some(_), .. } if attempt == container.attempt
    ));
}

#[test]
fn collect_ignores_unrelated_writes() {
    let w = common::worker();
    dispatch(&w, AgentCommand::Enroll).unwrap();
    let AgentReply::Launched { container, .. } =
        dispatch(&w, launch(10, common::request("collect"))).unwrap()
    else {
        panic!()
    };
    w.finish(container.attempt, 0);
    let collect = AgentCommand::Collect {
        attempt: container.attempt,
        digest: container.digest,
    };
    assert_eq!(
        during_unrelated_writes(&w, collect, 1),
        AgentReply::Collected
    );
    assert!(!w.container(container.attempt).exists());
}

#[test]
fn stopping_an_unseen_attempt_refuses_its_late_launch_before_create() {
    let w = common::worker();
    dispatch(&w, AgentCommand::Enroll).unwrap();
    let cmd = launch(1, common::request("late"));
    let AgentCommand::Launch(l) = &cmd else {
        unreachable!()
    };
    let attempt = l.attempt;
    let stop = AgentCommand::Stop {
        attempt,
        digest: l.resolved.digest.clone(),
        grace_period: 0,
    };
    assert!(matches!(dispatch(&w, stop), Ok(AgentReply::Stopped {
        attempt: id, execution: Execution::NeverStarted, ..
    }) if id == attempt));
    assert_eq!(dispatch(&w, cmd).unwrap(), super::CONFLICT);
    assert!(!w.container(attempt).exists());
    assert!(
        !fs::read_to_string(w.dir.path().join("calls"))
            .unwrap()
            .contains("\"create\"")
    );
}

#[test]
fn session_reloads_the_log_from_the_last_offset_after_exit() {
    let mut w = Arc::try_unwrap(common::worker()).ok().unwrap();
    w.worker.log_window = Some(Default::default());
    dispatch(&w, AgentCommand::Enroll).unwrap();
    let AgentReply::Launched { container, .. } =
        dispatch(&w, launch(1, common::request("log"))).unwrap()
    else {
        panic!()
    };
    let attempt = container.attempt;
    let read = |offset, limit| {
        let AgentReply::Logs(chunk) = dispatch(
            &w,
            AgentCommand::Logs {
                attempt,
                offset,
                limit,
            },
        )
        .unwrap() else {
            panic!()
        };
        chunk
    };
    w.set_logs(attempt, b"one\ntwo\n".to_vec());
    let first = read(0, 4);
    assert_eq!(first.bytes, b"one\n");
    assert!(!first.eof);

    w.set_logs(attempt, b"one\ntwo\nlast\n".to_vec());
    w.finish(attempt, 0);
    let rest = read(first.next_offset, MAX_CHUNK_BYTES);
    assert_eq!(rest.bytes, b"two\nlast\n");
    assert_eq!(rest.total, Some(rest.next_offset));
    assert!(rest.eof);
}

#[test]
fn admission_brackets_available_memory_with_resident_samples() {
    for (first, last, accept) in [
        (Some(6), Some(0), false),
        (Some(0), Some(6), false),
        (Some(6), None, false),
        (None, Some(6), false),
        (Some(6), Some(5), true),
    ] {
        let mut w = Arc::try_unwrap(common::worker()).ok().unwrap();
        dispatch(&w, AgentCommand::Enroll).unwrap();
        let mut holder = common::request("holder");
        holder.spec.resources.memory = 8 << 30;
        assert!(matches!(
            dispatch(&w, launch(1, holder)),
            Ok(AgentReply::Launched { .. })
        ));
        let path = w.container(AttemptId {
            job: JobId(1),
            number: 1,
        });
        let mut c: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        c[3]["Pid"] = 99.into();
        fs::write(path, serde_json::to_vec(&c).unwrap()).unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let residents = calls.clone();
        w.worker.resident = Box::new(move |pid, _| {
            assert_eq!(pid, 99);
            let mut history = residents.lock().unwrap();
            let value: Option<u64> = if history.is_empty() { first } else { last };
            history.push("resident");
            value.map(|gib| gib << 30)
        });
        let available = calls.clone();
        w.worker.sample = Box::new(move |_| {
            available.lock().unwrap().push("available");
            Ok(AdmissionEvidence {
                free_memory: 12 << 30,
                pressured: false,
                devices: vec![],
            })
        });
        let mut req = common::request("new");
        req.spec.resources.memory = 6 << 30;
        let reply = dispatch(&w, launch(2, req)).unwrap();
        if accept {
            assert!(matches!(reply, AgentReply::Launched { .. }));
        } else {
            assert_eq!(reply, AgentReply::Refused(PendingReason::FreeMemory));
        }
        assert_eq!(
            *calls.lock().unwrap(),
            ["resident", "available", "resident"]
        );
    }
}

fn launch_with_lookup(
    records: &str,
    account_is_volume: bool,
) -> Result<AgentReply, TransportError> {
    let mut w = Arc::try_unwrap(common::worker()).ok().unwrap();
    let dir = w.dir.path();
    let account = dir.join("account");
    let data = dir.join("data");
    fs::create_dir(&account).unwrap();
    fs::create_dir(&data).unwrap();
    let lookup = dir.join("getent");
    let records = records.replace("HOME", account.to_str().unwrap());
    fs::write(
        &lookup,
        format!("#!/bin/sh\ntest \"$1\" = passwd || exit 2\n{records}\n"),
    )
    .unwrap();
    fs::set_permissions(&lookup, fs::Permissions::from_mode(0o700)).unwrap();
    w.worker.getent = lookup.into();
    let volume = if account_is_volume { &account } else { &data };
    let mut policy = w.worker.lock().unwrap().policy;
    policy.volumes.insert(
        "samples".into(),
        WorkerVolume {
            path: volume.display().to_string(),
            read_only: true,
        },
    );
    fs::write(
        &w.worker.config,
        toml::to_string(&std::collections::BTreeMap::from([("worker", policy)])).unwrap(),
    )
    .unwrap();
    dispatch(&w, AgentCommand::Enroll).unwrap();
    let mut req = common::request("account");
    req.spec = parse_yaml("name: hello\nimage: img\nsource: {mode: none}\ncommand: [test]\nresources: {cpus: 1, memory: 4GiB}\nvolumes: [{name: samples, target: /data}]").unwrap();
    dispatch(&w, launch(1, req))
}

#[test]
fn lookup_must_return_one_matching_uid_and_protect_its_home() {
    let good = r#"echo "owner:x:$2:1::HOME:/bin/sh""#;
    assert_eq!(
        launch_with_lookup(good, true),
        Ok(AgentReply::Refused(PendingReason::Policy))
    );
    assert!(matches!(
        launch_with_lookup(good, false),
        Ok(AgentReply::Launched { .. })
    ));
    for bad in [
        "echo owner:x:4294967295:1::HOME:/bin/sh",
        &format!("{good}\n{good}"),
        "echo broken",
        "",
    ] {
        assert_eq!(launch_with_lookup(bad, false), Err(TransportError::Lost));
    }
}

#[test]
fn temporary_lookup_failure_is_unavailable() {
    assert_eq!(
        launch_with_lookup("exit 2", false),
        Err(TransportError::Lost)
    );
}

#[test]
fn queued_waiter_reopens_a_retired_job_lock() {
    use std::os::unix::fs::MetadataExt;
    let tmp = tempfile::tempdir().unwrap();
    let worker = DockerWorker::new(tmp.path().join("state"), tmp.path().join("jobs.toml"));
    let mut waiter = worker.lock().unwrap();
    let path = worker.root.join("job-1.lock");
    let old = super::operation_lock(&path).unwrap();
    std::thread::scope(|scope| {
        let thread = scope.spawn(move || waiter.job_lock(JobId(1)).unwrap());
        // Both callers have opened this exact inode. The waiter cannot
        // acquire its lock until the original holder retires it.
        while fs::read_dir("/proc/self/fd")
            .unwrap()
            .flatten()
            .filter(|e| fs::read_link(e.path()).is_ok_and(|p| p == path))
            .count()
            < 2
        {
            std::thread::yield_now();
        }
        let session = worker.lock().unwrap();
        session.retire_lock(JobId(1));
        assert!(!path.exists());
        let new = super::operation_lock(&path).unwrap();
        let expected = new.metadata().unwrap().ino();
        assert_ne!(old.metadata().unwrap().ino(), expected);
        drop(session);
        drop(old);
        drop(new);
        let held = thread.join().unwrap();
        assert_eq!(held.metadata().unwrap().ino(), expected);
    });
}

#[test]
fn locked_default_paths_ignore_environment() {
    if std::env::var_os("TRACTI_SYNTHETIC_LOCKED_PATHS").is_some() {
        let home = super::cli::account_home("/usr/bin/getent".as_ref()).unwrap();
        let worker = DockerWorker::locked(None, None).unwrap();
        assert_eq!(worker.root, home.join(".local/share/tracti/worker"));
        assert_eq!(worker.config, home.join(".config/tracti/jobs.toml"));
        assert_eq!(worker.docker, "/usr/bin/docker");
        // Inject only the account database result. Exercise the actual
        // default paths, policy reader and journal lock in a private home.
        let account = TempDir::new().unwrap();
        let config = account.path().join(".config/tracti/jobs.toml");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(config, "[worker]\nenabled=true\nreserve=12345\n").unwrap();
        let isolated = DockerWorker::locked_at(account.path().into(), None, None).unwrap();
        let session = isolated.lock().unwrap();
        assert!(session.policy.enabled);
        assert_eq!(session.policy.reserve, 12345);
        assert_eq!(
            session.root,
            account
                .path()
                .join(".local/share/tracti/worker")
                .canonicalize()
                .unwrap()
        );
        return;
    }
    let dir = TempDir::new().unwrap();
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command.env_clear().env("TMPDIR", dir.path());
    for key in [
        "TRACTI_SYNTHETIC_LOCKED_PATHS",
        "HOME",
        "PATH",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "TRACTI_DOCKER",
        "TRACTI_JOBS_CONFIG",
        "TRACTI_JOBS_STATE",
    ] {
        command.env(key, dir.path());
    }
    assert!(
        command
            .args([
                "--exact",
                "docker::tests::locked_default_paths_ignore_environment",
                "--test-threads=1"
            ])
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn a_create_published_after_fencing_is_removed_without_hiding_other_jobs() {
    for collect_first in [false, true] {
        let w = common::worker();
        dispatch(&w, AgentCommand::Enroll).unwrap();
        let cmd = launch(1, common::request("late-create"));
        let AgentCommand::Launch(l) = &cmd else {
            unreachable!()
        };
        let attempt = l.attempt;
        let digest = l.resolved.digest.clone();
        let fault = w.dir.path().join("fault");
        fs::write(&fault, "defer-create").unwrap();
        assert_eq!(dispatch(&w, cmd.clone()), Err(TransportError::Lost));
        fs::remove_file(&fault).unwrap();
        let fence = AgentCommand::Fence {
            attempt,
            digest: digest.clone(),
            grace_period: 0,
        };
        let collect = AgentCommand::Collect { attempt, digest };
        assert!(matches!(
            dispatch(&w, fence.clone()).unwrap(),
            AgentReply::Fenced { .. }
        ));
        if collect_first {
            assert_eq!(
                dispatch(&w, collect.clone()).unwrap(),
                AgentReply::Collected
            );
        }
        assert!(matches!(
            dispatch(&w, launch(2, common::request("other"))).unwrap(),
            AgentReply::Launched { .. }
        ));
        fs::rename(w.dir.path().join("pending"), w.container(attempt)).unwrap();
        fs::write(&fault, "bad-inspect").unwrap();
        assert_eq!(
            dispatch(&w, AgentCommand::Inspect),
            Err(TransportError::Lost)
        );
        assert!(w.container(attempt).exists());
        fs::write(&fault, if collect_first { "lost-remove" } else { "" }).unwrap();
        let AgentReply::Inventory(inv) = dispatch(&w, AgentCommand::Inspect).unwrap() else {
            panic!()
        };
        assert_eq!(inv.containers.len(), 1);
        assert_eq!(inv.containers[0].attempt.job, JobId(2));
        assert!(!w.container(attempt).exists());
        assert!(matches!(
            dispatch(&w, fence).unwrap(),
            AgentReply::Fenced { .. }
        ));
        assert_eq!(dispatch(&w, collect).unwrap(), AgentReply::Collected);
        assert_eq!(dispatch(&w, cmd).unwrap(), super::CONFLICT);
        assert_eq!(w.starts(), 1);
    }
}

#[test]
fn stop_replays_after_losing_the_reply_to_created_container_removal() {
    let w = common::worker();
    dispatch(&w, AgentCommand::Enroll).unwrap();
    let cmd = launch(1, common::request("created"));
    let AgentCommand::Launch(l) = &cmd else {
        unreachable!()
    };
    let attempt = l.attempt;
    let digest = l.resolved.digest.clone();
    let stop = AgentCommand::Stop {
        attempt,
        digest: digest.clone(),
        grace_period: 0,
    };
    w.next_launch(LaunchFault::LoseAfterCreate);
    assert_eq!(dispatch(&w, cmd.clone()), Err(TransportError::Lost));
    let fault = w.dir.path().join("fault");
    fs::write(&fault, "lost-remove").unwrap();
    assert_eq!(dispatch(&w, stop.clone()), Err(TransportError::Lost));
    assert!(!w.container(attempt).exists());
    fs::write(&fault, "omit-error").unwrap();
    assert_eq!(dispatch(&w, stop.clone()), Err(TransportError::Lost));
    fs::remove_file(fault).unwrap();
    for _ in 0..2 {
        assert_eq!(
            dispatch(&w, stop.clone()).unwrap(),
            AgentReply::Stopped {
                attempt,
                started_at: None,
                exit: None,
                execution: Execution::NeverStarted,
                oom_evidence: OomEvidence::Unknown,
            }
        );
    }
    assert_eq!(dispatch(&w, cmd).unwrap(), super::CONFLICT);
    assert_eq!(w.starts(), 0);
    assert_eq!(
        dispatch(&w, AgentCommand::Collect { attempt, digest }).unwrap(),
        AgentReply::Collected
    );
}

#[test]
fn lost_live_stop_requires_independent_absence_and_preserves_start() {
    let w = common::worker();
    dispatch(&w, AgentCommand::Enroll).unwrap();
    let AgentReply::Launched { container, .. } =
        dispatch(&w, launch(1, common::request("running"))).unwrap()
    else {
        panic!()
    };
    let stop = AgentCommand::Stop {
        attempt: container.attempt,
        digest: container.digest,
        grace_period: 0,
    };
    let fault = w.dir.path().join("fault");
    fs::write(&fault, "stop-error").unwrap();
    assert_eq!(dispatch(&w, stop.clone()), Err(TransportError::Lost));
    fs::remove_file(&fault).unwrap();
    w.vanish(container.attempt);
    fs::write(&fault, "omit-error").unwrap();
    assert_eq!(dispatch(&w, stop.clone()), Err(TransportError::Lost));
    fs::write(&fault, "no-events").unwrap();
    for _ in 0..2 {
        assert!(matches!(
            dispatch(&w, stop.clone()),
            Ok(AgentReply::Stopped {
                started_at: Some(_),
                exit: None,
                ..
            })
        ));
    }
}

#[test]
fn a_start_and_fast_exit_during_removal_survive_fence_replay() {
    for lost in [false, true] {
        let w = common::worker();
        dispatch(&w, AgentCommand::Enroll).unwrap();
        let cmd = launch(1, common::request("late-start"));
        let AgentCommand::Launch(l) = &cmd else {
            unreachable!()
        };
        let attempt = l.attempt;
        let fence = AgentCommand::Fence {
            attempt,
            digest: l.resolved.digest.clone(),
            grace_period: 0,
        };
        let fault = w.dir.path().join("fault");
        fs::write(&fault, "defer-start").unwrap();
        assert_eq!(dispatch(&w, cmd), Err(TransportError::Lost));
        fs::remove_file(&fault).unwrap();
        assert_eq!(w.starts(), 0);
        if lost {
            fs::write(&fault, "lost-remove").unwrap();
            assert_eq!(dispatch(&w, fence.clone()), Err(TransportError::Lost));
            fs::remove_file(&fault).unwrap();
        }
        let reply = dispatch(&w, fence.clone()).unwrap();
        assert_eq!(w.starts(), 1);
        assert!(!w.container(attempt).exists());
        let AgentReply::Fenced {
            started_at: Some(start),
            exit: Some(ref exit),
            ..
        } = reply
        else {
            panic!("lost execution evidence: {reply:?}")
        };
        assert_eq!(exit.code, 9);
        assert_eq!((exit.finished_at - start).num_milliseconds(), 1000);
        assert_eq!(dispatch(&w, fence).unwrap(), reply);
    }
}

#[test]
fn matching_start_and_die_without_create_charge_the_confirmed_run_once() {
    let dir = tempfile::tempdir().unwrap();
    let w = common::worker();
    let now = Arc::new(std::sync::atomic::AtomicI64::new(0));
    let offset = now.clone();
    let q = crate::Orchestrator::open(
        dir.path(),
        OrchestratorSettings {
            controller_id: "owner".into(),
            max_queued_per_submitter: 2,
            max_running_per_submitter: 2,
            bypass_limit: 1,
            max_launch_refusals: 1,
        },
        [("node".into(), w.clone() as Arc<dyn Worker>)].into(),
        Arc::new(move || common::clock()() + chrono::Duration::milliseconds(offset.load(SeqCst))),
    )
    .unwrap();
    q.add_node(&JobNodeInput {
        name: "node".into(),
        ssh: "local".into(),
        command: None,
    })
    .unwrap();
    let fault = w.dir.path().join("fault");
    fs::write(&fault, "defer-start").unwrap();
    let job = q.submit(&common::request("late")).unwrap().id;
    let attempt = AttemptId { job, number: 1 };
    q.tick().unwrap();
    // Include the synthetic Docker event times in the dispatch/receipt window.
    now.store(60_000, SeqCst);
    fs::write(&fault, "expired-events").unwrap();

    q.resolve_lost(attempt).unwrap();
    q.tick().unwrap();
    let d = q.get(job).unwrap();
    assert_eq!(d.job.state, JobState::ManuallyLost);
    assert_eq!(d.attempts[0].exit.as_ref().unwrap().code, 9);
    assert_eq!(
        q.stats(&JobStatsQuery::default()).unwrap().nodes["node"].core_ms,
        1000
    );
    q.remove(job).unwrap();
}

#[test]
fn large_owner_listing_pages_one_complete_snapshot_across_agent_calls() {
    let w = common::worker();
    dispatch(&w, AgentCommand::Enroll).unwrap();
    w.next_launch(LaunchFault::FastExit(0));
    let AgentReply::Launched { container, .. } =
        dispatch(&w, launch(1, common::request("short"))).unwrap()
    else {
        panic!()
    };
    let controller = "c".repeat(512);
    let mut session = w.worker.lock().unwrap();
    let journal = &mut session.journal;
    journal.controller = Some(controller.clone());
    let worker_id = journal.worker_id.clone();
    let template = serde_json::to_vec(&journal.attempts[&container.name]).unwrap();
    let mut data: serde_json::Value =
        serde_json::from_slice(&fs::read(w.container(container.attempt)).unwrap()).unwrap();
    data[2]["tracti.controller"] = controller.clone().into();
    const COUNT: u64 = 4096;
    for job in 1..=COUNT {
        let attempt = AttemptId {
            job: JobId(job),
            number: 1,
        };
        let id = format!("{job:056x}00000001");
        data[0] = id.clone().into();
        data[1] = format!("/{}", attempt.container_name()).into();
        data[2]["tracti.job"] = job.to_string().into();
        fs::write(w.container(attempt), serde_json::to_vec(&data).unwrap()).unwrap();
        journal.container_ids.insert(attempt.container_name(), id);
        journal.attempts.insert(
            attempt.container_name(),
            serde_json::from_slice(&template).unwrap(),
        );
    }
    journal.save(&w.worker.root).unwrap();
    drop(session);
    let call = |command| {
        w.worker
            .call(AgentRequest {
                protocol: JOBS_AGENT_PROTOCOL,
                request_id: u64::MAX,
                worker_id: Some(worker_id.clone()),
                controller_id: controller.clone(),
                command,
            })
            .unwrap()
            .reply
    };
    let AgentReply::InventoryPage {
        snapshot,
        offset: 0,
        total,
        mut bytes,
    } = call(AgentCommand::Inspect)
    else {
        panic!()
    };
    assert_eq!(bytes.len(), INVENTORY_PAGE_BYTES);
    assert!(total > MAX_FRAME_BYTES as u64);
    // Change Docker between calls. Continuation must use exactly the
    // original sampled bytes even though each call reopens the journal.
    w.vanish(AttemptId {
        job: JobId(COUNT),
        number: 1,
    });
    while (bytes.len() as u64) < total {
        let AgentReply::InventoryPage {
            bytes: next,
            offset,
            ..
        } = call(AgentCommand::InventoryPage {
            snapshot: snapshot.clone(),
            offset: bytes.len() as u64,
        })
        else {
            panic!()
        };
        assert_eq!(offset, bytes.len() as u64);
        assert!(!next.is_empty());
        bytes.extend(next);
    }
    assert_eq!(crate::input::sha256(&bytes), snapshot);
    let inv: Inventory = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(inv.containers.len() as u64, COUNT);
    assert_eq!(inv.containers.last().unwrap().attempt.job, JobId(COUNT));
}

fn edit_state(w: &TestWorker, attempt: AttemptId, change: impl FnOnce(&mut serde_json::Value)) {
    let path = w.container(attempt);
    let mut data: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    change(&mut data[3]);
    fs::write(path, serde_json::to_vec(&data).unwrap()).unwrap();
}

#[test]
fn removal_replays_every_journal_state_through_collection() {
    // Every dispatch reopens the journal. Drop the first Stop or Fence
    // reply, then repeat both commands before and after losing Collect.
    for (state, expected, code) in [
        ("absent", "never_started", None),
        ("refused", "never_started", None),
        ("lost-create", "never_started", None),
        ("defer-create", "never_started", None),
        ("start-error", "unknown", None),
        ("no-run", "never_started", None),
        ("die-only", "started", Some(137)),
        ("running", "started", Some(143)),
        ("exited", "started", Some(12)),
        ("collect-first", "started", Some(0)),
        ("dead", "started", None),
        ("removed-exit", "started", Some(12)),
    ] {
        for fence_first in [false, true] {
            let w = common::worker();
            dispatch(&w, AgentCommand::Enroll).unwrap();
            let launch = launch(1, common::request(state));
            let AgentCommand::Launch(l) = &launch else {
                unreachable!()
            };
            let attempt = l.attempt;
            let digest = l.resolved.digest.clone();
            let fault = w.dir.path().join("fault");
            let call = |cmd| dispatch(&w, cmd);
            let stop = AgentCommand::Stop {
                attempt,
                digest: digest.clone(),
                grace_period: 0,
            };
            let fence = AgentCommand::Fence {
                attempt,
                digest: digest.clone(),
                grace_period: 0,
            };
            let collect = AgentCommand::Collect { attempt, digest };
            match state {
                "absent" => assert_eq!(call(collect.clone()).unwrap(), AgentReply::NotFound),
                "refused" => {
                    w.set_enabled(false);
                    assert_eq!(
                        call(launch.clone()).unwrap(),
                        AgentReply::Refused(PendingReason::Disabled)
                    );
                    w.set_enabled(true);
                }
                "lost-create" | "defer-create" | "start-error" | "no-run" | "die-only" => {
                    let mode = match state {
                        "no-run" => "start-error",
                        "die-only" => "defer-start",
                        _ => state,
                    };
                    fs::write(&fault, mode).unwrap();
                    assert_eq!(call(launch.clone()), Err(TransportError::Lost));
                }
                _ => {
                    assert!(matches!(
                        call(launch.clone()),
                        Ok(AgentReply::Launched { .. })
                    ));
                    if state == "dead" {
                        edit_state(&w, attempt, |s| s["Status"] = "dead".into());
                    } else if state == "collect-first" {
                        w.finish(attempt, 0);
                        assert_eq!(call(collect.clone()).unwrap(), AgentReply::Collected);
                    } else if state != "running" {
                        w.finish(attempt, 12);
                        assert!(matches!(
                            call(AgentCommand::Inspect),
                            Ok(AgentReply::Inventory(_))
                        ));
                        if state == "removed-exit" {
                            w.vanish(attempt);
                        }
                    }
                }
            }
            let first = if fence_first { &fence } else { &stop };
            if matches!(state, "dead" | "start-error" | "lost-create" | "die-only") {
                fs::write(&fault, "lost-remove").unwrap();
                assert_eq!(call(first.clone()), Err(TransportError::Lost));
                assert!(!w.container(attempt).exists());
            }
            fs::write(
                &fault,
                match state {
                    "die-only" => "die-only",
                    "no-run" => "",
                    _ => "no-events",
                },
            )
            .unwrap();
            w.lose_next_stop_reply();
            assert_eq!(call(first.clone()), Err(TransportError::Lost));
            let mut replies = None;
            for pass in 0..3 {
                let s = call(stop.clone()).unwrap();
                if pass == 2 || state == "collect-first" {
                    assert!(!w.dir.path().join("state/job-1.lock").exists());
                }
                let f = call(fence.clone()).unwrap();
                if pass == 2 || state == "collect-first" {
                    assert!(!w.dir.path().join("state/job-1.lock").exists());
                }
                let AgentReply::Stopped {
                    started_at, exit, ..
                } = &s
                else {
                    panic!("{state}: {s:?}")
                };
                assert!(
                    matches!(&f, AgentReply::Fenced {started_at: t, exit: e, ..} if t == started_at && e == exit)
                );
                assert_eq!(exit.as_ref().map(|e| e.code), code, "{state}");
                if state == "die-only" {
                    assert!(started_at.is_none());
                    assert!(exit.as_ref().unwrap().oom);
                }
                if state == "dead" {
                    assert!(started_at.is_some());
                }
                for (reply, key) in [(&s, "stopped"), (&f, "fenced")] {
                    assert_eq!(
                        serde_json::to_value(reply).unwrap()[key]["execution"],
                        expected,
                        "{state}"
                    );
                }
                if let Some(pair) = replies.replace((s, f)) {
                    assert_eq!(Some(pair), replies, "{state}");
                }
                if pass == 0 {
                    fs::write(&fault, "no-events").unwrap();
                    if w.container(attempt).exists() {
                        fs::write(&fault, "lost-remove").unwrap();
                        assert_eq!(call(collect.clone()), Err(TransportError::Lost));
                        fs::write(&fault, "no-events").unwrap();
                    }
                } else {
                    assert_eq!(call(collect.clone()).unwrap(), AgentReply::Collected);
                }
                assert_eq!(call(launch.clone()).unwrap(), super::CONFLICT);
                assert!(
                    matches!(call(AgentCommand::Inspect), Ok(AgentReply::Inventory(i)) if i.containers.is_empty())
                );
            }
            assert!(w.starts() <= 1);
        }
    }
}

#[test]
fn a_confirmed_start_survives_failed_post_start_inspection() {
    let w = common::worker();
    dispatch(&w, AgentCommand::Enroll).unwrap();
    let launch = launch(1, common::request("start"));
    let AgentCommand::Launch(l) = &launch else {
        unreachable!()
    };
    let fault = w.dir.path().join("fault");
    fs::write(&fault, "lose-start-inspection").unwrap();
    assert_eq!(dispatch(&w, launch.clone()), Err(TransportError::Lost));
    w.vanish(l.attempt);
    fs::write(fault, "no-events").unwrap();
    let reply = dispatch(
        &w,
        AgentCommand::Fence {
            attempt: l.attempt,
            digest: l.resolved.digest.clone(),
            grace_period: 0,
        },
    )
    .unwrap();
    assert!(
        matches!(
            reply,
            AgentReply::Fenced {
                execution: Execution::Started,
                started_at: None,
                exit: None,
                ..
            }
        ),
        "{reply:?}"
    );
}

#[test]
fn a_verified_exit_survives_failed_host_sampling() {
    let w = common::worker();
    dispatch(&w, AgentCommand::Enroll).unwrap();
    let launch = launch(1, common::request("sample"));
    let AgentCommand::Launch(l) = &launch else {
        unreachable!()
    };
    dispatch(&w, launch.clone()).unwrap();
    w.finish(l.attempt, 9);
    let fault = w.dir.path().join("fault");
    fs::write(&fault, "info-error").unwrap();
    assert_eq!(
        dispatch(&w, AgentCommand::Inspect),
        Err(TransportError::Lost)
    );
    w.vanish(l.attempt);
    fs::write(fault, "no-events").unwrap();
    let reply = dispatch(
        &w,
        AgentCommand::Stop {
            attempt: l.attempt,
            digest: l.resolved.digest.clone(),
            grace_period: 0,
        },
    )
    .unwrap();
    assert!(
        matches!(
            reply,
            AgentReply::Stopped {
                exit: Some(ExitStatus { code: 9, .. }),
                ..
            }
        ),
        "{reply:?}"
    );
}

#[test]
fn inspect_during_removal_preserves_exit_even_if_both_replies_and_events_are_lost() {
    let w = common::worker();
    dispatch(&w, AgentCommand::Enroll).unwrap();
    let launch = launch(1, common::request("delayed"));
    let AgentCommand::Launch(l) = &launch else {
        unreachable!()
    };
    let attempt = l.attempt;
    let fence = AgentCommand::Fence {
        attempt,
        digest: l.resolved.digest.clone(),
        grace_period: 0,
    };
    let fault = w.dir.path().join("fault");
    fs::write(&fault, "defer-start").unwrap();
    assert_eq!(dispatch(&w, launch), Err(TransportError::Lost));
    fs::write(&fault, "pause-lost-remove").unwrap();
    std::thread::scope(|scope| {
        let first = scope.spawn(|| dispatch(&w, fence.clone()));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !w.dir.path().join("waiting").exists() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        w.finish(attempt, 9);
        edit_state(&w, attempt, |s| {
            s["StartedAt"] = "2026-12-20T00:00:00Z".into();
            s["OOMKilled"] = true.into();
        });
        let before = dispatch(&w, AgentCommand::Inspect);
        fs::write(w.dir.path().join("resume"), "").unwrap();
        assert!(
            matches!(before, Ok(AgentReply::Inventory(i)) if i.containers[0].exit.as_ref().unwrap().oom)
        );
        assert_eq!(first.join().unwrap(), Err(TransportError::Lost));
    });
    fs::write(&fault, "no-events").unwrap();
    for _ in 0..2 {
        assert!(matches!(
            dispatch(&w, fence.clone()),
            Ok(AgentReply::Fenced {
                started_at: Some(_),
                exit: Some(ExitStatus {
                    code: 9,
                    oom_evidence: OomEvidence::Inspect,
                    ..
                }),
                ..
            })
        ));
    }
    assert_eq!(w.starts(), 1);
}

fn queue_at(dir: &TempDir, w: &Arc<TestWorker>) -> crate::Orchestrator {
    crate::Orchestrator::open(
        dir.path(),
        OrchestratorSettings {
            controller_id: "owner".into(),
            max_queued_per_submitter: 8,
            max_running_per_submitter: 4,
            bypass_limit: 1,
            max_launch_refusals: 1,
        },
        [("node".into(), w.clone() as Arc<dyn Worker>)].into(),
        common::clock(),
    )
    .unwrap()
}

fn enroll(q: &crate::Orchestrator) {
    q.add_node(&JobNodeInput {
        name: "node".into(),
        ssh: "local".into(),
        command: None,
    })
    .unwrap();
}

#[test]
fn cancellation_reopens_after_lost_dead_removal_ack() {
    let dir = tempfile::tempdir().unwrap();
    let w = common::worker();
    let q = queue_at(&dir, &w);
    enroll(&q);
    let job = q.submit(&common::request("gone")).unwrap().id;
    q.tick().unwrap();
    let attempt = q.get(job).unwrap().attempts[0].clone();
    edit_state(&w, attempt.id, |s| s["Status"] = "dead".into());
    w.lose_next_stop_reply();
    assert_eq!(q.cancel(job).unwrap().state, JobState::CancelRequested);
    assert!(!w.container(attempt.id).exists());
    drop(q);
    let q = queue_at(&dir, &w);
    q.tick().unwrap();
    let d = q.get(job).unwrap();
    assert_eq!(d.job.state, JobState::Cancelled);
    assert_eq!(d.attempts[0].started_at, attempt.started_at);
    assert_eq!(q.nodes().unwrap()[0].reserved.as_ref().unwrap().cpus, 0);
}

#[test]
fn permanent_event_loss_releases_capacity_and_reports_unknown_execution() {
    let dir = tempfile::tempdir().unwrap();
    let w = common::worker();
    let q = queue_at(&dir, &w);
    enroll(&q);
    let job = q.submit(&common::request("gone")).unwrap().id;
    let fault = w.dir.path().join("fault");
    fs::write(&fault, "start-error").unwrap();
    q.tick().unwrap();
    fs::write(&fault, "no-events").unwrap();
    let attempt = AttemptId { job, number: 1 };
    w.lose_next_stop_reply();
    assert!(q.resolve_lost(attempt).is_err());
    assert!(!w.container(attempt).exists());
    assert_eq!(
        q.resolve_lost(attempt).unwrap().state,
        JobState::ManuallyLost
    );
    drop(q);
    let q = queue_at(&dir, &w);
    let d = serde_json::to_value(q.get(job).unwrap()).unwrap();
    assert_eq!(d["attempts"][0]["execution"], "unknown");
    assert_eq!(q.nodes().unwrap()[0].reserved.as_ref().unwrap().cpus, 0);
    assert_eq!(w.starts(), 0);
}

#[test]
fn unconfirmed_oom_without_an_exit_survives_removal() {
    let w = common::worker();
    dispatch(&w, AgentCommand::Enroll).unwrap();
    let AgentReply::Launched { container: c, .. } =
        dispatch(&w, launch(1, common::request("oom"))).unwrap()
    else {
        panic!()
    };
    edit_state(&w, c.attempt, |s| {
        s["Status"] = "dead".into();
        s["OOMKilled"] = true.into();
    });
    dispatch(&w, AgentCommand::Inspect).unwrap();
    w.vanish(c.attempt);
    fs::write(w.dir.path().join("fault"), "no-events").unwrap();
    let reply = dispatch(
        &w,
        AgentCommand::Stop {
            attempt: c.attempt,
            digest: c.digest,
            grace_period: 0,
        },
    )
    .unwrap();
    assert!(
        matches!(
            reply,
            AgentReply::Stopped {
                execution: Execution::Started,
                oom_evidence: OomEvidence::Inspect,
                exit: None,
                ..
            }
        ),
        "{reply:?}"
    );
}

#[test]
fn inspect_recovers_only_confirmed_exits_after_container_pruning() {
    for confirmed in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let w = common::worker();
        let q = queue_at(&dir, &w);
        enroll(&q);
        let job = q.submit(&common::request("original")).unwrap().id;
        q.tick().unwrap();
        let id = q.get(job).unwrap().attempts[0].id;
        w.finish(id, 9);
        edit_state(&w, id, |s| s["Status"] = "dead".into());
        // The worker saw a timestamp without a confirmed exit. Lose this
        // reply, and the later correction if Docker provides one.
        dispatch(&w, AgentCommand::Inspect).unwrap();
        if confirmed {
            w.finish(id, 0);
            dispatch(&w, AgentCommand::Inspect).unwrap();
        }
        w.vanish(id);
        q.tick().unwrap();
        let d = q.get(job).unwrap();
        let reserved = q.nodes().unwrap().remove(0).reserved.unwrap().cpus;
        if confirmed {
            assert_eq!(d.job.state, JobState::Succeeded);
            assert_eq!(d.attempts[0].exit.as_ref().unwrap().code, 0);
            assert_eq!(reserved, 0);
        } else {
            assert_eq!(d.job.state, JobState::Uncertain);
            assert!(d.attempts[0].exit.is_none());
            assert_eq!(reserved, 1);
        }
        let next = q.submit(&common::request("next")).unwrap().id;
        q.tick().unwrap();
        if confirmed {
            assert_eq!(q.get(next).unwrap().job.state, JobState::Running);
            q.remove(job).unwrap();
            assert_eq!(q.plan(&common::request("plan")).unwrap().pending, None);
        } else {
            assert_eq!(q.get(next).unwrap().job.state, JobState::Queued);
        }
    }
}

#[test]
fn unconfirmed_exit_does_not_release_capacity_on_a_missing_listing() {
    let w = common::worker();
    dispatch(&w, AgentCommand::Enroll).unwrap();
    let mut req = common::request("full");
    req.spec.resources.cpus = 4;
    let AgentReply::Launched { container: c, .. } = dispatch(&w, launch(1, req)).unwrap() else {
        panic!()
    };
    w.finish(c.attempt, 9);
    edit_state(&w, c.attempt, |s| s["Status"] = "dead".into());
    dispatch(&w, AgentCommand::Inspect).unwrap();
    w.vanish(c.attempt);
    let reply = dispatch(&w, launch(2, common::request("queued"))).unwrap();
    assert!(matches!(reply, AgentReply::Refused(_)), "{reply:?}");
    assert!(matches!(
        dispatch(
            &w,
            AgentCommand::Fence {
                attempt: c.attempt,
                digest: c.digest,
                grace_period: 0,
            }
        ),
        Ok(AgentReply::Fenced {
            exit: Some(ExitStatus { code: 9, .. }),
            ..
        })
    ));
    assert!(matches!(
        dispatch(&w, launch(3, common::request("admit"))),
        Ok(AgentReply::Launched { .. })
    ));
}

#[test]
fn verified_exit_survives_a_later_conflict_in_the_batch() {
    let w = common::worker();
    dispatch(&w, AgentCommand::Enroll).unwrap();
    let run = |n| {
        let AgentReply::Launched { container, .. } =
            dispatch(&w, launch(n, common::request("job"))).unwrap()
        else {
            panic!()
        };
        container
    };
    let a = run(1);
    let b = run(2);
    w.finish(a.attempt, 11);
    let path = w.container(b.attempt);
    let mut data: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    data[2]["tracti.digest"] = "bad".into();
    fs::write(path, serde_json::to_vec(&data).unwrap()).unwrap();
    assert_eq!(
        dispatch(&w, AgentCommand::Inspect),
        Err(TransportError::Lost)
    );
    w.vanish(a.attempt);
    fs::write(w.dir.path().join("fault"), "no-events").unwrap();
    let reply = dispatch(
        &w,
        AgentCommand::Stop {
            attempt: a.attempt,
            digest: a.digest,
            grace_period: 0,
        },
    )
    .unwrap();
    assert!(
        matches!(
            reply,
            AgentReply::Stopped {
                exit: Some(ExitStatus { code: 11, .. }),
                ..
            }
        ),
        "{reply:?}"
    );
}

#[test]
fn dead_container_retains_positive_evidence_through_output_cleanup_failure() {
    let w = common::worker();
    dispatch(&w, AgentCommand::Enroll).unwrap();
    let AgentReply::Launched { container, .. } =
        dispatch(&w, launch(1, common::request("cleanup"))).unwrap()
    else {
        panic!()
    };
    let attempt = container.attempt;
    w.finish(attempt, 137);
    edit_state(&w, attempt, |s| {
        s["Status"] = "dead".into();
        s["OOMKilled"] = true.into();
    });
    let stop = AgentCommand::Stop {
        attempt,
        digest: container.digest.clone(),
        grace_period: 0,
    };
    let collect = AgentCommand::Collect {
        attempt,
        digest: container.digest,
    };
    let reply = dispatch(&w, stop.clone()).unwrap();
    assert!(matches!(
        reply,
        AgentReply::Stopped {
            exit: Some(ExitStatus {
                code: 137,
                oom: true,
                ..
            }),
            ..
        }
    ));
    let output = w.worker.root.join("outputs/1");
    fs::remove_dir(&output).unwrap();
    fs::write(&output, []).unwrap();
    assert!(matches!(
        dispatch(&w, collect.clone()),
        Ok(AgentReply::OutputCleanupFailed { .. })
    ));
    assert_eq!(dispatch(&w, stop.clone()).unwrap(), reply);
    fs::remove_file(output).unwrap();
    assert_eq!(dispatch(&w, collect).unwrap(), AgentReply::Collected);
    assert_eq!(dispatch(&w, stop).unwrap(), reply);
}

#[test]
fn stop_and_fence_stop_verified_writers_even_with_undecodable_state() {
    for fence in [false, true] {
        let w = common::worker();
        dispatch(&w, AgentCommand::Enroll).unwrap();
        let AgentReply::Launched { container, .. } =
            dispatch(&w, launch(1, common::request("writer"))).unwrap()
        else {
            panic!()
        };
        let Container {
            attempt, digest, ..
        } = container;
        edit_state(&w, attempt, |s| s["FinishedAt"] = serde_json::Value::Null);
        assert_eq!(
            dispatch(
                &w,
                AgentCommand::Collect {
                    attempt,
                    digest: digest.clone()
                }
            ),
            Ok(AgentReply::Invalid)
        );
        let command = if fence {
            AgentCommand::Fence {
                attempt,
                digest,
                grace_period: 0,
            }
        } else {
            AgentCommand::Stop {
                attempt,
                digest,
                grace_period: 0,
            }
        };
        // The stand-in requires a full ID and writes a readable exit on stop.
        let ack = dispatch(&w, command.clone()).unwrap();
        let exit = match &ack {
            AgentReply::Fenced { exit, .. } if fence => exit,
            AgentReply::Stopped { exit, .. } if !fence => exit,
            _ => panic!("{ack:?}"),
        };
        assert_eq!(exit.as_ref().unwrap().code, 143);
        assert_eq!(dispatch(&w, command).unwrap(), ack);
    }
}

#[test]
fn undecodable_after_stop_requires_proof_of_removal() {
    let w = common::worker();
    dispatch(&w, AgentCommand::Enroll).unwrap();
    let AgentReply::Launched { container, .. } =
        dispatch(&w, launch(1, common::request("writer"))).unwrap()
    else {
        panic!()
    };
    let Container {
        attempt, digest, ..
    } = container;
    edit_state(&w, attempt, |s| s["StartedAt"] = serde_json::Value::Null);
    let command = AgentCommand::Stop {
        attempt,
        digest,
        grace_period: 0,
    };
    fs::write(w.dir.path().join("fault"), "lost-remove").unwrap();
    assert_eq!(dispatch(&w, command.clone()), Err(TransportError::Lost));
    assert!(!w.container(attempt).exists());
    assert!(matches!(
        dispatch(&w, command),
        Ok(AgentReply::Stopped { .. })
    ));
}

#[test]
fn collection_of_an_undecodable_confirmed_exit_unblocks_placement() {
    let dir = tempfile::tempdir().unwrap();
    let w = common::worker();
    let q = queue_at(&dir, &w);
    enroll(&q);
    w.next_launch(LaunchFault::FastExit(0));
    let job = q.submit(&common::request("done")).unwrap().id;
    q.tick().unwrap();
    let done = q.get(job).unwrap();
    assert_eq!(done.job.state, JobState::Succeeded);
    let id = done.attempts[0].id;
    edit_state(&w, id, |s| s["FinishedAt"] = serde_json::Value::Null);
    let next = q.submit(&common::request("next")).unwrap().id;
    q.tick().unwrap();
    assert_eq!(
        q.get(next).unwrap().job.pending,
        Some(PendingReason::InventoryConflict)
    );
    q.remove(job).unwrap();
    assert!(!w.container(id).exists());
    q.tick().unwrap();
    assert_eq!(q.get(next).unwrap().job.state, JobState::Running);
}

#[test]
fn undecodable_state_is_local_to_a_verified_attempt() {
    for retained in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let w = common::worker();
        let q = queue_at(&dir, &w);
        enroll(&q);
        let bad = q.submit(&common::request("bad")).unwrap().id;
        let good = q.submit(&common::request("healthy")).unwrap().id;
        if retained {
            w.next_launch(LaunchFault::FastExit(0));
        }
        q.tick().unwrap();
        let a = q.get(bad).unwrap().attempts[0].id;
        let b = q.get(good).unwrap().attempts[0].id;
        edit_state(&w, a, |s| s["FinishedAt"] = serde_json::Value::Null);
        w.finish(b, 17);
        let AgentReply::Inventory(inv) = dispatch(&w, AgentCommand::Inspect).unwrap() else {
            panic!()
        };
        assert_eq!(inv.containers.len(), 2);
        let c = &inv.containers[0];
        assert_eq!(c.attempt, a);
        assert!(
            c.unconfirmed_status.is_some()
                && c.exit.is_none()
                && c.started_at.is_none()
                && c.resident.is_none()
        );
        assert_eq!(inv.containers[1].exit.as_ref().unwrap().code, 17);
        let conflict = retained.then_some(PendingReason::InventoryConflict);
        let plan = common::request("plan");
        assert_eq!(q.plan(&plan).unwrap().pending, conflict);
        let next = q.submit(&common::request("next")).unwrap().id;
        q.tick().unwrap();
        assert_eq!(q.get(good).unwrap().job.state, JobState::Failed);
        assert_eq!(
            q.get(bad).unwrap().job.state,
            if retained {
                JobState::Succeeded
            } else {
                JobState::Uncertain
            }
        );
        let next = q.get(next).unwrap().job;
        assert_eq!(next.pending, conflict);
        assert_eq!(
            next.state,
            if retained {
                JobState::Queued
            } else {
                JobState::Running
            }
        );
        assert_eq!(q.plan(&plan).unwrap().pending, conflict);
        let node = q.nodes().unwrap().remove(0);
        // The cached node summary has reservations but no live container
        // identities. Plan and dispatch above use the verified sample.
        if retained {
            assert_eq!(node.blocked, conflict);
        }
        assert_eq!(node.reserved.unwrap().cpus, if retained { 0 } else { 2 });
        let mut big = common::request("full");
        big.spec.resources.cpus = 4;
        assert_eq!(
            q.plan(&big).unwrap().pending,
            conflict.or(Some(PendingReason::CpuPool))
        );
        assert_eq!(
            dispatch(&w, launch(5, big)).unwrap(),
            AgentReply::Refused(PendingReason::CpuPool)
        );
        assert!(matches!(
            dispatch(&w, launch(6, common::request("fits"))),
            Ok(AgentReply::Launched { .. })
        ));
        fs::write(w.dir.path().join("fault"), "bad-inspect").unwrap();
        assert_eq!(
            dispatch(&w, AgentCommand::Inspect),
            Err(TransportError::Lost)
        );
    }
}
#[test]
fn slow_oom_queries_share_one_inventory_budget() {
    let w = common::worker();
    dispatch(&w, AgentCommand::Enroll).unwrap();
    for job in 1..=3 {
        w.next_launch(LaunchFault::FastExit(137));
        dispatch(&w, launch(job, common::request("memory"))).unwrap();
    }
    fs::write(w.dir.path().join("fault"), "slow-oom").unwrap();
    let start = std::time::Instant::now();
    let AgentReply::Inventory(inv) = dispatch(&w, AgentCommand::Inspect).unwrap() else {
        panic!()
    };
    let elapsed = start.elapsed();
    assert_eq!(inv.containers.len(), 3);
    assert!(
        inv.containers
            .iter()
            .all(|c| c.exit.as_ref().unwrap().oom_evidence == OomEvidence::Unknown)
    );
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "optional probes took {elapsed:?}"
    );
}
#[test]
fn positive_oom_upgrades_only_the_original_exit_without_retiming() {
    for same_exit in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let w = common::worker();
        let q = queue_at(&dir, &w);
        enroll(&q);
        w.next_launch(LaunchFault::FastExit(137));
        let job = q.submit(&common::request("memory")).unwrap().id;
        q.tick().unwrap();
        let before = q.get(job).unwrap();
        let stats = q.stats(&JobStatsQuery::default()).unwrap();
        let mut expected = before.clone();
        let a = &mut expected.attempts[0];
        let exit = a.exit.as_mut().unwrap();
        assert_eq!(exit.oom_evidence, OomEvidence::Unknown);
        if same_exit {
            exit.oom = true;
            exit.oom_evidence = OomEvidence::Event;
        } else {
            w.finish(a.id, 137); // same code, different raw finish time
        }
        fs::write(w.dir.path().join("oom"), "event").unwrap();
        q.tick().unwrap();
        drop(q);
        let q = queue_at(&dir, &w);
        assert_eq!(q.get(job).unwrap(), expected);
        assert_eq!(q.stats(&JobStatsQuery::default()).unwrap(), stats);
    }
}

#[test]
fn full_journal_stops_verified_writers_but_withholds_acknowledgement() {
    for fence in [true, false] {
        let w = common::worker();
        dispatch(&w, AgentCommand::Enroll).unwrap();
        let AgentReply::Launched { container: c, .. } =
            dispatch(&w, launch(1, common::request("writer"))).unwrap()
        else {
            panic!()
        };
        let attempt = c.attempt;
        let cmd = |digest| {
            if fence {
                AgentCommand::Fence {
                    attempt,
                    digest,
                    grace_period: 0,
                }
            } else {
                AgentCommand::Stop {
                    attempt,
                    digest,
                    grace_period: 0,
                }
            }
        };
        let journal = w.worker.root.join("journal.json");
        let original = fs::read(&journal).unwrap();
        let full = w.worker.root.join("full");
        fs::write(&full, []).unwrap();
        assert_eq!(dispatch(&w, cmd("e".repeat(64))).unwrap(), super::CONFLICT);
        let state = || {
            serde_json::from_slice::<serde_json::Value>(&fs::read(w.container(attempt)).unwrap())
                .unwrap()[3]["Status"]
                .clone()
        };
        assert_eq!(state(), "running");
        let reply = dispatch(&w, cmd(c.digest.clone()));
        assert_eq!(state(), "exited");
        assert_eq!(
            serde_json::to_value(reply.unwrap()).unwrap(),
            "storage_full"
        );
        assert_eq!(fs::read(journal).unwrap(), original);
        fs::remove_file(full).unwrap();
        let ack = dispatch(&w, cmd(c.digest.clone())).unwrap();
        assert!(matches!(
            ack,
            AgentReply::Stopped { exit: Some(_), .. } | AgentReply::Fenced { exit: Some(_), .. }
        ));
        assert_eq!(dispatch(&w, cmd(c.digest)).unwrap(), ack);
        assert_eq!(w.starts(), 1);
    }
}
