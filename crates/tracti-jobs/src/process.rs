//! Bounded agent exchanges. After the first byte any loss is ambiguous.
pub(crate) mod ssh;
use crate::{TransportError, Worker};
use rustix::fs::{OFlags, fcntl_setfl};
use std::{
    io::{self, Read, Write},
    os::unix::process::CommandExt,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tracti_model::jobs::*;

#[derive(Clone)]
pub(crate) struct Lease(pub crate::store::Store, pub JobNode);
impl Lease {
    pub fn current(&self) -> bool {
        self.0.read(|db| db.current(&self.1)).unwrap_or(false)
    }
}

#[derive(Default)]
struct ExchangeState<'a> {
    lease: Option<&'a Lease>,
    response: bool,
    probe: bool,
    exit: Option<i32>,
    #[cfg(feature = "test-deadlines")]
    expiry: Option<PathBuf>,
}
impl ExchangeState<'_> {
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
    shutdown: Arc<AtomicBool>,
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

    pub(crate) fn with_shutdown(mut self, shutdown: Arc<AtomicBool>) -> Self {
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
            // Ctrl-C belongs to the foreground client, which issues Stop.
            .process_group(0)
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
                Err(e) if state.probe && e.kind() == io::ErrorKind::BrokenPipe => break,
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
            if !eof {
                match reader.read(&mut buf) {
                    Ok(0) if keep_open => return Err(io::ErrorKind::UnexpectedEof.into()),
                    Ok(0) => eof = true,
                    Ok(n) => {
                        state.response = true;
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
                state.exit = status.code();
                if status.success() && output.pop() == Some(b'\n') && !output.contains(&b'\n') {
                    return Ok(output);
                }
                // Already reaped. An empty response fails JSON decoding.
                return Ok(Vec::new());
            }
            thread::sleep(Duration::from_millis(1));
        }
        Err(io::ErrorKind::TimedOut.into())
    }
}

fn terminate(mut child: Child) {
    // No wait has consumed the leader on this path. Its id cannot
    // have been reused by another process group.
    use rustix::process::{Pid, Signal, kill_process_group};
    if let Some(group) = Pid::from_raw(child.id() as i32) {
        let _ = kill_process_group(group, Signal::KILL);
    }
    let _ = child.kill();
    crate::docker::process::reap(child);
}

fn budget(command: &AgentCommand) -> Duration {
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
        if self.shutdown.load(Ordering::Acquire) {
            return Err(NotSent);
        }
        let child = self.command().spawn().map_err(|_| Unreachable)?;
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
            &self.shutdown,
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
            terminate(child);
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
    fn prewrite_deadline_proves_non_delivery() {
        let worker = ProcessWorker::local("/usr/bin/cat".into());
        let child = worker.command().spawn().unwrap();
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
        let child = worker.command().spawn().unwrap();
        thread::scope(|scope| {
            let result = scope.spawn(|| {
                worker.receive(child, b"{", Instant::now() + Duration::from_secs(120), 0)
            });
            while !script.with_extension("ready").exists() {
                assert!(!result.is_finished());
                thread::sleep(Duration::from_millis(1));
            }
            worker.shutdown.store(true, Ordering::Release);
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
        let mut child = worker.command().spawn().unwrap();
        let leader = child.id();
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
                    let mut child = self.1.command().spawn().unwrap();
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
