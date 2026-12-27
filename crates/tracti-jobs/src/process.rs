//! Bounded agent exchanges. After the first byte any loss is ambiguous.
pub(crate) mod ssh;
use crate::{TransportError, Worker};
use rustix::fs::{OFlags, fcntl_setfl};
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
use std::{
    io::{self, Read, Write},
    os::unix::process::CommandExt,
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tracti_model::jobs::*;
use tracti_tailnet::child::{ManagedChild, SpawnManaged};

// A single-exchange agent can rely on its local parent to retire the
// whole group, even when the parent aborts the exchange mid-command.
const EXCHANGE_PARENT: &str = "TRACTI_JOBS_EXCHANGE_PARENT";

/// One lifetime for both the scheduler and the HTTP queue. The lock
/// covers only spawn, registration and group termination. Neither SQLite
/// nor a blocking wait for a child can delay shutdown while holding it.
#[derive(Default)]
pub struct JobShutdown {
    pub(crate) stopped: AtomicBool,
    groups: std::sync::Mutex<std::collections::HashSet<Pid>>,
}

impl JobShutdown {
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub fn stop(&self) {
        let groups = self.groups.lock().unwrap();
        self.stopped.store(true, Ordering::Release);
        for &group in groups.iter() {
            let _ = kill_process_group(group, Signal::KILL);
        }
    }

    fn spawn(self: &Arc<Self>, command: &mut Command) -> Result<Child, TransportError> {
        let mut groups = self.groups.lock().unwrap();
        if self.is_stopped() {
            return Err(TransportError::NotSent);
        }
        // Ctrl-C belongs to the foreground client, which issues Stop.
        let leader = command
            .process_group(0)
            .spawn_managed()
            .map_err(|_| TransportError::Unreachable)?;
        let group = Pid::from_raw(leader.id() as i32).expect("positive child pid");
        groups.insert(group);
        Ok(Child::new(leader, Some((group, self.clone()))))
    }
}

pub(crate) struct Child {
    leader: ManagedChild,
    group: Option<(Pid, Arc<JobShutdown>)>,
    stdin: Option<std::process::ChildStdin>,
    pub(crate) stdout: Option<std::process::ChildStdout>,
    stderr: Option<std::process::ChildStderr>,
}

impl Child {
    fn new(mut leader: ManagedChild, group: Option<(Pid, Arc<JobShutdown>)>) -> Self {
        Self {
            stdin: leader.stdin.take(),
            stdout: leader.stdout.take(),
            stderr: leader.stderr.take(),
            leader,
            group,
        }
    }

    pub(crate) fn helper(command: &mut Command) -> io::Result<Self> {
        use rustix::process::{getpgrp, getpid, getppid};
        let parent = std::env::var(EXCHANGE_PARENT)
            .ok()
            .and_then(|value| value.parse().ok())
            .and_then(Pid::from_raw);
        if parent.is_some() && parent == getppid() && getpgrp() == getpid() {
            return Ok(Self::new(command.spawn_managed()?, None));
        }
        // Standalone, remote and persistent agents have no such owner.
        Arc::new(JobShutdown::default())
            .spawn(command)
            .map_err(|_| io::Error::other("worker subprocess unavailable"))
    }

    pub(crate) fn try_wait(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        // Pin the leader's PID until no shutdown path can signal the
        // group. A successful leader may also leave descendants behind.
        let flags = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        if let Some((group, _)) = &self.group
            && waitid(WaitId::Pid(*group), flags)?.is_none()
        {
            return Ok(None);
        }
        self.retire();
        self.leader.try_wait()
    }

    fn retire(&mut self) {
        if let Some((group, owner)) = self.group.take() {
            let mut groups = owner.groups.lock().unwrap();
            groups.remove(&group);
            let _ = kill_process_group(group, Signal::KILL);
        }
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        if self.group.is_none() {
            // Also end an inherited helper immediately on a local timeout.
            // kill() is a no-op if try_wait has already reaped it.
            let _ = self.leader.kill();
        }
        // ManagedChild can reap only after the registration is gone.
        self.retire();
    }
}

#[derive(Clone)]
pub(crate) struct Lease(pub crate::store::Store, pub JobNode);
impl Lease {
    pub fn current(&self) -> bool {
        #[cfg(feature = "test-deadlines")]
        crate::pause_fixture("lease");
        self.0.read(|db| db.current(&self.1)).unwrap_or(false)
    }
}

#[derive(Default)]
struct ExchangeState<'a> {
    diagnostics: Vec<u8>,
    truncated: bool,
    status: Option<std::process::ExitStatus>,
    lease: Option<&'a Lease>,
    #[cfg(feature = "test-deadlines")]
    expiry: Option<PathBuf>,
}
impl ExchangeState<'_> {
    fn read_diagnostics(&mut self, pipe: &mut impl Read, buf: &mut [u8]) -> bool {
        // Never fail an exchange because stderr was noisy. Limit work per
        // poll and discard an oversized diagnostic rather than classifying
        // a partial line as if it were the last one.
        let mut progress = false;
        for _ in 0..32 {
            let Ok(n) = pipe.read(buf) else { break };
            if n == 0 {
                break;
            }
            progress = true;
            if !self.truncated {
                if self.diagnostics.len() + n > 16 * 1024 {
                    self.truncated = true;
                    self.diagnostics.clear();
                } else {
                    self.diagnostics.extend_from_slice(&buf[..n]);
                }
            }
        }
        progress
    }
    fn expired(&self, end: Instant) -> bool {
        #[cfg(feature = "test-deadlines")]
        if self.expiry.as_ref().is_some_and(|p| p.exists()) {
            return true;
        }
        Instant::now() >= end
    }
    // Interlock one nonblocking pipe write with route removal, including
    // removal by another process. Never sleep or wait for the agent in SQL.
    fn write(&self, mut write: impl FnMut() -> io::Result<usize>) -> io::Result<usize> {
        let Some(lease) = self.lease else {
            return write();
        };
        lease
            .0
            .tx(|db| {
                if !db.current(&lease.1)? {
                    return Ok(Err(io::ErrorKind::NotConnected.into()));
                }
                Ok(write())
            })
            .map_err(io::Error::other)?
    }
}

pub struct ProcessWorker {
    pub(crate) lease: Option<Lease>,
    executable: PathBuf,
    shutdown: Arc<JobShutdown>,
    #[cfg(test)]
    script: Option<PathBuf>,
}

impl ProcessWorker {
    pub fn local(executable: PathBuf) -> Self {
        Self {
            executable,
            lease: None,
            shutdown: Default::default(),
            #[cfg(test)]
            script: None,
        }
    }

    pub(crate) fn with_shutdown(mut self, shutdown: Arc<JobShutdown>) -> Self {
        self.shutdown = shutdown;
        self
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.executable);
        // Test fixtures are data for a stable interpreter. Neither writing
        // nor reaping a script races another thread's exec of that path.
        #[cfg(test)]
        if let Some(script) = &self.script {
            cmd.arg(script);
        }
        cmd.args(["jobs", "agent"])
            .env(EXCHANGE_PARENT, std::process::id().to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        cmd
    }

    fn exchange(
        shutdown: &AtomicBool,
        keep_open: bool,
        child: &mut Child,
        mut input: &[u8],
        written: &mut bool,
        deadline: Instant,
        state: &mut ExchangeState<'_>,
    ) -> io::Result<Vec<u8>> {
        let mut writer = child.stdin.take().expect("piped stdin");
        let mut reader = child.stdout.take().expect("piped stdout");
        fcntl_setfl(&writer, OFlags::NONBLOCK)?;
        fcntl_setfl(&reader, OFlags::NONBLOCK)?;
        // Only diagnostic SSH exchanges pipe stderr here. Drain a bounded
        // amount alongside stdout so neither pipe can block the other.
        let mut stderr = child.stderr.take();
        if let Some(pipe) = stderr.as_ref() {
            fcntl_setfl(pipe, OFlags::NONBLOCK)?;
        }
        let mut output = Vec::new();
        let mut buf = [0; 8192];
        let mut eof = false;
        while !input.is_empty() {
            if shutdown.load(Ordering::Acquire) || state.expired(deadline) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match state.write(|| {
                if state.expired(deadline) {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                let n = writer.write(input)?;
                *written |= n > 0;
                Ok(n)
            }) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    *written = true;
                    input = &input[n..];
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(1))
                }
                // A failed SSH connection may close stdin before Hello.
                Err(e) if stderr.is_some() && e.kind() == io::ErrorKind::BrokenPipe => break,
                Err(e) => return Err(e),
            }
        }
        // The agent loops until EOF.
        if keep_open {
            child.stdin = Some(writer);
        } else {
            drop(writer);
        }
        let mut check = Instant::now() + Duration::from_millis(50);
        while !shutdown.load(Ordering::Acquire) && !state.expired(deadline) {
            if Instant::now() >= check {
                if state.lease.is_some_and(|l| !l.current()) {
                    return Err(io::ErrorKind::NotConnected.into());
                }
                check = Instant::now() + Duration::from_millis(50);
            }
            let drained = stderr
                .as_mut()
                .is_some_and(|pipe| state.read_diagnostics(pipe, &mut buf));
            if !eof {
                match reader.read(&mut buf) {
                    Ok(0) if keep_open => return Err(io::ErrorKind::UnexpectedEof.into()),
                    Ok(0) => eof = true,
                    Ok(n) => {
                        if output.len() + n > MAX_FRAME_BYTES + 1 {
                            return Err(io::ErrorKind::InvalidData.into());
                        }
                        output.extend_from_slice(&buf[..n]);
                        if keep_open && buf[..n].contains(&b'\n') {
                            if output.pop() != Some(b'\n') || output.contains(&b'\n') {
                                return Err(io::ErrorKind::InvalidData.into());
                            }
                            child.stdout = Some(reader);
                            return Ok(output);
                        }
                        continue;
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e),
                }
            }
            if eof && let Some(status) = child.try_wait()? {
                state.status = Some(status);
                if let Some(pipe) = stderr.as_mut() {
                    // Catch a diagnostic written between the last poll and exit.
                    // A descendant retaining stderr cannot hold up a valid reply.
                    state.read_diagnostics(pipe, &mut buf);
                }
                if !input.is_empty() {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                if status.success() && output.pop() == Some(b'\n') && !output.contains(&b'\n') {
                    return Ok(output);
                }
                // Already reaped. An empty response fails JSON decoding.
                return Ok(Vec::new());
            }
            if !drained {
                thread::sleep(Duration::from_millis(1));
            }
        }
        Err(io::ErrorKind::TimedOut.into())
    }
}

pub(crate) fn budget(command: &AgentCommand) -> Duration {
    use AgentCommand::*;
    match command {
        Launch(_) => Duration::from_secs(180),
        Stop { grace_period, .. } | Fence { grace_period, .. } => {
            Duration::from_secs(120 + u64::from((*grace_period).min(MAX_GRACE_SECONDS)))
        }
        Wait { timeout_ms, .. } => {
            Duration::from_secs(60) + Duration::from_millis((*timeout_ms).min(MAX_WAIT_MS).into())
        }
        Inspect | Collect { .. } | Logs { .. } | PutArtifact { last: true, .. } => {
            Duration::from_secs(120)
        }
        _ => Duration::from_secs(60),
    }
}

impl Worker for ProcessWorker {
    fn call(&self, request: AgentRequest) -> Result<AgentResponse, TransportError> {
        use TransportError::*;
        let mut input = serde_json::to_vec(&request).map_err(|_| InvalidFrame)?;
        if input.len() > MAX_FRAME_BYTES {
            return Err(InvalidFrame);
        }
        input.push(b'\n');
        let deadline = Instant::now() + budget(&request.command);
        let child = self.shutdown.spawn(&mut self.command())?;
        self.receive(child, &input, deadline, request.request_id)
    }
}

impl ProcessWorker {
    fn receive(
        &self,
        mut child: Child,
        input: &[u8],
        deadline: Instant,
        request_id: u64,
    ) -> Result<AgentResponse, TransportError> {
        use TransportError::Lost;
        // An empty slice is used only when a test has already sent a frame.
        let mut written = input.is_empty();
        let Ok(bytes) = Self::exchange(
            &self.shutdown.stopped,
            false,
            &mut child,
            input,
            &mut written,
            deadline,
            &mut ExchangeState {
                lease: self.lease.as_ref(),
                ..Default::default()
            },
        ) else {
            drop(child);
            return Err(if written {
                Lost
            } else {
                TransportError::NotSent
            });
        };
        if self.lease.as_ref().is_some_and(|l| !l.current()) {
            return Err(Lost);
        }
        let response: AgentResponse = serde_json::from_slice(&bytes).map_err(|_| Lost)?;
        if response.protocol != JOBS_AGENT_PROTOCOL || response.request_id != request_id {
            return Err(Lost);
        }
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn oversized_diagnostics_drain_multiple_reads_but_yield_to_stdout() {
        let mut pipe = io::Cursor::new(vec![0; 1024 * 1024]);
        let mut state = ExchangeState::default();
        let mut buf = [0; 8192];
        state.read_diagnostics(&mut pipe, &mut buf);
        assert!(state.truncated && state.diagnostics.is_empty());
        let offset = pipe.position();
        assert!((4 * 8192..1024 * 1024).contains(&offset), "{offset}");
        state.read_diagnostics(&mut pipe, &mut buf);
        assert!(pipe.position() >= offset + 2 * 8192);
        assert!(state.truncated && state.diagnostics.is_empty());
    }

    #[test]
    fn shutdown_stops_an_idle_group_and_prevents_new_spawns() {
        let owner = Arc::new(JobShutdown::default());
        let mut child = owner
            .spawn(Command::new("/usr/bin/sleep").arg("60"))
            .unwrap();
        owner.stop();
        assert!(matches!(
            owner.spawn(&mut Command::new("/usr/bin/false")),
            Err(TransportError::NotSent)
        ));
        let until = Instant::now() + Duration::from_secs(5);
        while child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(1));
        }
        assert!(owner.groups.lock().unwrap().is_empty());
    }

    #[test]
    fn prewrite_deadline_proves_non_delivery() {
        let worker = ProcessWorker::local("/usr/bin/cat".into());
        let child = worker.shutdown.spawn(&mut worker.command()).unwrap();
        assert_eq!(
            worker.receive(child, b"{}\n", Instant::now(), 0),
            Err(TransportError::NotSent)
        );
    }

    #[test]
    fn shutdown_after_one_written_byte_is_ambiguous() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("agent");
        fs::write(
            &script,
            r#"import os,sys,time
assert os.read(0,1)==b'{'
open(sys.argv[0]+'.ready','w').close()
time.sleep(120)
"#,
        )
        .unwrap();
        let worker = ProcessWorker {
            executable: "/usr/bin/python3".into(),
            lease: None,
            script: Some(script.clone()),
            shutdown: Default::default(),
        };
        let child = worker.shutdown.spawn(&mut worker.command()).unwrap();
        thread::scope(|scope| {
            let result = scope.spawn(|| {
                worker.receive(child, b"{", Instant::now() + Duration::from_secs(120), 0)
            });
            while !script.with_extension("ready").exists() {
                assert!(!result.is_finished());
                thread::sleep(Duration::from_millis(1));
            }
            worker.shutdown.stop();
            assert_eq!(result.join().unwrap(), Err(TransportError::Lost));
        });
    }

    #[test]
    fn deadline_terminates_descendants_and_reaps_the_agent() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("agent");
        fs::write(
            &script,
            r#"import os,time
if os.fork()==0:
    print(os.getpid(),flush=True)
time.sleep(60)
"#,
        )
        .unwrap();
        let worker = ProcessWorker {
            executable: "/usr/bin/python3".into(),
            shutdown: Default::default(),
            lease: None,
            script: Some(script),
        };
        let mut child = worker.shutdown.spawn(&mut worker.command()).unwrap();
        let leader = child.leader.id();
        child.stdin.as_mut().unwrap().write_all(b"{}\n").unwrap();
        let mut line = String::new();
        use std::io::BufRead;
        io::BufReader::new(child.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        let pid = line.trim().parse::<u32>().unwrap();
        assert_eq!(
            worker.receive(child, &[], Instant::now(), 0),
            Err(TransportError::Lost)
        );
        while std::path::Path::new(&format!("/proc/{leader}")).exists() {
            thread::sleep(Duration::from_millis(1));
        }
        while let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) {
            if status.contains("State:\tZ") || status.contains("State:\tX") {
                break;
            }
            // A surviving descendant would still have the sleep syscall.
            assert!(
                !status.contains("State:\tS")
                    || status
                        .lines()
                        .any(|l| l.starts_with("ShdPnd:") && l.ends_with("0100"))
            );
            thread::yield_now();
        }
    }

    #[test]
    fn only_one_complete_bounded_response_and_a_clean_exit_count() {
        let dir = tempfile::tempdir().unwrap();
        let missing = ProcessWorker::local(dir.path().join("missing"));
        let mut req = AgentRequest {
            protocol: JOBS_AGENT_PROTOCOL,
            request_id: 5,
            worker_id: None,
            controller_id: "test".into(),
            command: AgentCommand::Enroll,
        };
        assert_eq!(missing.call(req.clone()), Err(TransportError::Unreachable));
        let agent = ProcessWorker {
            executable: "/usr/bin/python3".into(),
            shutdown: Default::default(),
            lease: None,
            script: Some(dir.path().join("agent")),
        };
        for body in [
            "sys.stdout.write(reply[:-2])",
            "print('garbage')",
            "print(' '*(1024*1024)+reply)",
            "print(reply); print(reply)",
            "print(reply); sys.exit(1)",
            "print(reply.replace('5','6'))",
            "print(reply)",
        ] {
            let script = format!(
                r#"#!/usr/bin/python3
import sys,time
assert sys.argv[1:]==['jobs','agent']
sys.stdin.read()
reply='{{"protocol":1,"request_id":5,"reply":"enrolled"}}'
{body}"#
            );
            fs::write(agent.script.as_ref().unwrap(), script).unwrap();
            let result = agent.call(req.clone());
            if body == "print(reply)" {
                assert_eq!(result.unwrap().reply, AgentReply::Enrolled);
            } else {
                assert_eq!(result, Err(TransportError::Lost), "{body}");
            }
        }
        req.controller_id = "a".repeat(MAX_FRAME_BYTES);
        assert_eq!(agent.call(req), Err(TransportError::InvalidFrame));
    }
}

#[cfg(test)]
mod recovery {
    use super::*;
    use crate::{FakeWorker, Orchestrator, parse_yaml};
    use std::{fs, sync::Arc};

    // Lose the response *after* a durable side effect. A fresh inventory
    // must adopt the container without issuing a second launch.
    struct Fault(Arc<FakeWorker>, ProcessWorker);
    impl Worker for Fault {
        fn call(&self, req: AgentRequest) -> Result<AgentResponse, TransportError> {
            if matches!(req.command, AgentCommand::Launch(_)) {
                self.0.call(req.clone())?;
                if fs::read_to_string(self.1.script.as_ref().unwrap())
                    .unwrap()
                    .contains("ready")
                {
                    let mut child = self.1.shutdown.spawn(&mut self.1.command()).unwrap();
                    let input = serde_json::to_vec(&req).unwrap();
                    child.stdin.as_mut().unwrap().write_all(&input).unwrap();
                    child.stdin.as_mut().unwrap().write_all(b"\n").unwrap();
                    let mut ready = [0; 6];
                    child
                        .stdout
                        .as_mut()
                        .unwrap()
                        .read_exact(&mut ready)
                        .unwrap();
                    assert_eq!(&ready, b"ready\n");
                    return self.1.receive(
                        child,
                        &[],
                        Instant::now() + Duration::from_millis(10),
                        req.request_id,
                    );
                }
                return self.1.call(req);
            }
            self.0.call(req)
        }
    }

    #[test]
    fn process_faults_leave_one_uncertain_then_adopted_attempt_and_no_queue_fds() {
        for fault in [
            "print('oops')",
            "sys.stdout.write('{')",
            "print('x'*1048577)",
            "print('ready',flush=True); time.sleep(600)",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("agent");
            fs::write(
                &script,
                format!(
                    r#"#!/usr/bin/python3
import os,sys,time
sys.stdin.readline()
with open(sys.argv[0]+'.fds','w') as out:
    for fd in os.listdir('/proc/self/fd'):
        try: print(os.readlink('/proc/self/fd/'+fd),file=out)
        except FileNotFoundError: pass
{fault}"#
                ),
            )
            .unwrap();
            let process = ProcessWorker {
                lease: None,
                script: Some(script.clone()),
                executable: "/usr/bin/python3".into(),
                shutdown: Default::default(),
            };
            let worker = Arc::new(FakeWorker::new(
                WorkerPolicy {
                    enabled: true,
                    pool: ResourcePool {
                        cpus: 1,
                        memory: 1 << 30,
                    },
                    allowed_images: ["img".into()].into(),
                    ..Default::default()
                },
                AdmissionEvidence {
                    free_memory: 1 << 30,
                    pressured: false,
                    devices: vec![],
                },
                Arc::new(chrono::Utc::now),
            ));
            let proxy = Arc::new(Fault(worker.clone(), process)) as Arc<dyn Worker>;
            let q = Orchestrator::open(
                dir.path(),
                OrchestratorSettings {
                    controller_id: "test".into(),
                    max_queued_per_submitter: 2,
                    max_running_per_submitter: 1,
                    bypass_limit: 1,
                    max_launch_refusals: 1,
                },
                [("node".into(), proxy)].into(),
                Arc::new(chrono::Utc::now),
            )
            .unwrap();
            q.add_node(&JobNodeInput {
                name: "node".into(),
                ssh: "local".into(),
                command: None,
            })
            .unwrap();
            let request=SubmitJob{
                spec:parse_yaml("name: test\nimage: img\ncommand: [test]\nresources: {cpus: 1, memory: 8MiB}\nsource: {mode: none}").unwrap(),
                artifact:None,idempotency_key:"test".into(),
                context:SubmissionContext {transport:None,submitter:"test".into(),machine:"here".into(),project:"test".into(),
                    tags:vec![],session:None,rex_pane:None},
            };
            let id = q.submit(&request).unwrap().id;
            q.tick().unwrap();
            assert_eq!(q.get(id).unwrap().job.state, JobState::Uncertain);
            assert!(
                !fs::read_to_string(script.with_extension("fds"))
                    .unwrap()
                    .contains("jobs.db")
            );
            q.submit(&request).unwrap();
            q.tick().unwrap();
            assert_eq!(q.get(id).unwrap().job.state, JobState::Running);
            assert_eq!(worker.starts(), 1);
        }
    }
}
