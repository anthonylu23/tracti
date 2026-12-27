//! Dedicated OpenSSH transport. Only replayable chunks share a connection.
mod diagnostics;
mod probe;
enum Mode {
    Normal,
    Bulk,
    Diagnostic,
    Loss,
}
use super::*;
use std::{
    collections::BTreeMap,
    os::unix::fs::MetadataExt,
    path::Path,
    sync::{Mutex, mpsc},
};

pub(crate) const KEY: &str = "jobs_ed25519";
const MAX_REQUESTS: usize = 256;
const IDLE: Duration = Duration::from_secs(15);

pub(crate) fn valid(destination: &str) -> bool {
    let Some((user, host)) = destination.split_once('@') else {
        return false;
    };
    destination.len() <= 320
        && valid_name(user)
        && !host.is_empty()
        && !host.starts_with('-')
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_:".contains(&b))
}

fn private_key(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|m| {
        m.is_file()
            && m.uid() == rustix::process::geteuid().as_raw()
            && m.mode() & 0o7777 == 0o600
            && m.nlink() == 1
    })
}

#[derive(Clone)]
struct Endpoint {
    destination: String,
    identity: PathBuf,
    shutdown: Arc<JobShutdown>,
    lease: Option<Lease>,
}

impl Endpoint {
    fn revoked(&self) -> bool {
        self.shutdown.is_stopped() || self.lease.as_ref().is_some_and(|l| !l.current())
    }
    fn progress(&self) -> ExchangeState<'_> {
        ExchangeState {
            lease: self.lease.as_ref(),
            #[cfg(feature = "test-deadlines")]
            expiry: std::env::var_os("TRACTI_TEST_SSH_EXPIRY").map(Into::into),
            ..Default::default()
        }
    }
    fn spawn(&self) -> Result<Child, TransportError> {
        self.spawn_for(Mode::Bulk)
    }
    fn spawn_for(&self, mode: Mode) -> Result<Child, TransportError> {
        if !valid(&self.destination) || !private_key(&self.identity) || self.revoked() {
            return Err(TransportError::NotSent);
        }
        let program = std::env::var_os("TRACTI_SSH").unwrap_or_else(|| "ssh".into());
        let mut command = Command::new(program);
        command
            .env("LC_ALL", "C")
            .env("SHELL", "/bin/sh")
            .env_remove("ENV")
            .env_remove("BASH_ENV");
        // A local transport may exec the agent directly. OpenSSH does
        // not forward this marker to a remote agent.
        if !matches!(mode, Mode::Bulk) {
            command.env(EXCHANGE_PARENT, std::process::id().to_string());
        }
        if matches!(mode, Mode::Loss) {
            command.args([
                "-o",
                "PermitLocalCommand=yes",
                "-o",
                "LocalCommand=echo tracti-probe-authenticated",
            ]);
        }
        command
            .args([
                "-F",
                "/dev/null",
                "-T",
                "-a",
                "-x",
                "-o",
                "BatchMode=yes",
                "-o",
                "ClearAllForwardings=yes",
                "-o",
                "ForwardAgent=no",
                "-o",
                "ForwardX11=no",
                "-o",
                "ConnectTimeout=5",
                "-o",
                "ServerAliveInterval=5",
                "-o",
                "ServerAliveCountMax=2",
                "-o",
                "IdentitiesOnly=yes",
                "-o",
                "IdentityAgent=none",
                "-o",
                "PreferredAuthentications=publickey",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "UpdateHostKeys=no",
                "-i",
            ])
            .arg(&self.identity)
            .arg("--")
            .arg(&self.destination)
            .arg("tracti jobs agent --forced")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if matches!(mode, Mode::Normal | Mode::Bulk) {
                Stdio::null()
            } else {
                Stdio::piped()
            });
        // Missing local program or identity does not prove a remote
        // worker is down. Never authorize forced loss on this evidence.
        self.shutdown
            .spawn(&mut command)
            .map_err(|_| TransportError::NotSent)
    }

    fn one(&self, frame: &Frame, diagnostic: Option<&mut NodeProbe>) -> Reply {
        let mode = if diagnostic.is_some() {
            Mode::Diagnostic
        } else {
            Mode::Normal
        };
        let mut child = self.spawn_for(mode)?;
        let mut written = false;
        let mut state = self.progress();
        let result = match ProcessWorker::exchange(
            &self.shutdown.stopped,
            false,
            &mut child,
            &frame.bytes,
            &mut written,
            frame.deadline,
            &mut state,
        ) {
            Ok(_) if self.revoked() => Err(TransportError::Lost),
            Ok(bytes) => frame.decode(bytes),
            Err(_) => Err(if written {
                TransportError::Lost
            } else {
                TransportError::NotSent
            }),
        };
        drop(child);
        if let Some(info) = diagnostic
            && !self.revoked()
        {
            self.describe(frame, &state, &result, info);
        }
        result
    }

    fn bulk(&self, rx: mpsc::Receiver<Exchange>) {
        let mut session = None;
        let mut count = 0;
        let mut idle = Instant::now() + IDLE;
        while !self.revoked() && Instant::now() < idle {
            let (frame, tx) = match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(pair) => pair,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(_) => break,
            };
            // Only the idempotent operations below get here. On
            // loss retry exactly the same bytes, including the offset.
            let mut result = Err(TransportError::NotSent);
            for _ in 0..2 {
                if Instant::now() >= frame.deadline || self.revoked() {
                    break;
                }
                if count == MAX_REQUESTS {
                    session = None;
                    count = 0;
                }
                if session.is_none() {
                    let Ok(child) = self.spawn() else { break };
                    session = Some(child);
                    count = 0;
                }
                count += 1;
                let mut written = false;
                result = ProcessWorker::exchange(
                    &self.shutdown.stopped,
                    true,
                    session.as_mut().unwrap(),
                    &frame.bytes,
                    &mut written,
                    frame.deadline,
                    &mut self.progress(),
                )
                .map_err(|_| TransportError::Lost)
                .and_then(|bytes| frame.decode(bytes));
                if result.is_ok() {
                    break;
                }
                session = None;
            }
            if self.revoked() {
                break;
            }
            let _ = tx.send(result);
            idle = Instant::now() + IDLE;
        }
    }
}

type Reply = Result<AgentResponse, TransportError>;
type Exchange = (Frame, mpsc::Sender<Reply>);

struct Frame {
    id: u64,
    bytes: Vec<u8>,
    hello: bool,
    deadline: Instant,
}

impl Frame {
    fn decode(&self, bytes: Vec<u8>) -> Reply {
        #[derive(serde::Deserialize)]
        struct Header {
            protocol: u32,
            request_id: u64,
        }
        let h: Header = serde_json::from_slice(&bytes).map_err(|_| TransportError::Lost)?;
        if h.request_id != self.id {
            return Err(TransportError::Lost);
        }
        if h.protocol != JOBS_AGENT_PROTOCOL {
            // Report only the envelope for diagnostics. Never interpret
            // a foreign protocol's payload, even on an apparent refusal.
            if self.hello {
                return Ok(AgentResponse {
                    worker_now: None,
                    protocol: h.protocol,
                    request_id: self.id,
                    reply: AgentReply::Invalid,
                });
            }
            return Err(TransportError::Lost);
        }
        serde_json::from_slice(&bytes).map_err(|_| TransportError::Lost)
    }
}

// Scope a retry to what failed. In particular, a lost reply (even an SSH
// exit 255) says nothing about the availability of a different command.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Operation {
    Route,
    Enroll,
    Inspect,
    Page(String, u64),
    Launch(AttemptId),
    Wait(AttemptId),
    Stop(AttemptId),
    Fence(AttemptId),
    Collect(AttemptId),
    Logs(AttemptId, u64),
    Manifest(AttemptId),
    Output(AttemptId, OutputPath, u64),
    Upload(String),
}

impl Operation {
    fn key(command: &AgentCommand) -> Option<Self> {
        use AgentCommand::*;
        Some(match command {
            Hello => return None, // Explicit probes are always fresh.
            Enroll => Self::Enroll,
            Inspect => Self::Inspect,
            InventoryPage { snapshot, offset } => Self::Page(snapshot.clone(), *offset),
            Launch(l) => Self::Launch(l.attempt),
            Wait { attempt, .. } => Self::Wait(*attempt),
            Stop { attempt, .. } => Self::Stop(*attempt),
            Fence { attempt, .. } => Self::Fence(*attempt),
            Collect { attempt, .. } => Self::Collect(*attempt),
            Logs {
                attempt, offset, ..
            } => Self::Logs(*attempt, *offset),
            OutputManifest { attempt } => Self::Manifest(*attempt),
            ReadOutput {
                attempt,
                path,
                offset,
                ..
            } => Self::Output(*attempt, path.clone(), *offset),
            HasArtifact { sha256 } | PutArtifact { sha256, .. } => Self::Upload(sha256.clone()),
        })
    }

    // Only a matching acknowledgement completes an operation. The fence
    // digest and final-chunk flag are request details, not separate timers.
    fn completed(&self, command: &AgentCommand, result: &Reply) -> Option<bool> {
        use AgentReply::*;
        let Ok(response) = result else {
            return Some(false);
        };
        Some(match (self, &response.reply) {
            (Self::Enroll, Enrolled)
            | (Self::Inspect, Inventory(_) | InventoryPage { .. })
            | (Self::Page(..), InventoryPage { .. })
            | (Self::Wait(_), NotFound)
            | (Self::Collect(_), Collected)
            | (Self::Logs(..), Logs(_) | NotFound | SecretWithheld)
            | (Self::Manifest(_), NotFound | SecretWithheld)
            | (Self::Output(..), OutputChunk(_) | NotFound | SecretWithheld) => true,
            (Self::Manifest(id), OutputManifest(m)) => m.attempt == *id,
            (Self::Launch(id), Launched { container, .. })
            | (Self::Wait(id), Observed(container)) => container.attempt == *id,
            (Self::Stop(id), Stopped { attempt, .. }) => attempt == id,
            (
                Self::Fence(id),
                Fenced {
                    attempt, digest, ..
                },
            ) => {
                attempt == id
                    && matches!(command, AgentCommand::Fence { digest: sent, .. } if digest == sent)
            }
            // A missing tree or intermediate chunk preserves the failure count.
            (Self::Upload(_), Artifact { present: false }) => return None,
            (Self::Upload(_), Artifact { present: true }) => {
                !matches!(command, AgentCommand::PutArtifact { last: false, .. })
            }
            _ => false,
        })
    }
}

pub(crate) struct SshWorker {
    endpoint: Endpoint,
    sessions: Mutex<Vec<mpsc::SyncSender<Exchange>>>,
    failures: Mutex<BTreeMap<Operation, (u32, Instant)>>,
    route_check_due: AtomicBool,
    #[cfg(test)]
    pub(crate) retry_time: Mutex<Option<Instant>>,
}

impl SshWorker {
    pub(crate) fn new(
        dir: &Path,
        destination: &str,
        shutdown: Arc<JobShutdown>,
        lease: Option<Lease>,
    ) -> Self {
        Self {
            endpoint: Endpoint {
                destination: destination.into(),
                identity: dir.join(KEY),
                shutdown,
                lease,
            },
            sessions: Mutex::default(),
            failures: Mutex::default(),
            route_check_due: AtomicBool::new(true),
            #[cfg(test)]
            retry_time: Mutex::default(),
        }
    }

    fn retry_now(&self) -> Instant {
        #[cfg(test)]
        if let Some(now) = *self.retry_time.lock().unwrap() {
            return now;
        }
        Instant::now()
    }

    fn delayed(&self, key: &Operation) -> bool {
        let failures = self.failures.lock().unwrap();
        let now = self.retry_now();
        // Only a fresh route check can reopen a failed route.
        (*key != Operation::Route && failures.contains_key(&Operation::Route))
            || failures.get(key).is_some_and(|(_, until)| now < *until)
    }

    fn record(&self, key: Operation, success: bool) {
        let mut failures = self.failures.lock().unwrap();
        if success {
            failures.remove(&key);
            return;
        }
        let now = self.retry_now();
        // Discard old attempt, page and file keys once retries have ceased.
        failures.retain(|k, (_, until)| {
            *k == Operation::Route || now < *until + Duration::from_secs(30)
        });
        let (count, until) = failures.entry(key).or_insert((0, now));
        *until = now + Duration::from_secs((1u64 << *count).min(30));
        *count = (*count + 1).min(5);
    }

    // Check a new or doubtful scheduler route before fanning out. EOF without any
    // request exercises SSH and agent startup without invoking Docker or
    // attributing a job-specific failure to the whole destination.
    pub(crate) fn check_route(&self) -> bool {
        if self.delayed(&Operation::Route) {
            return false;
        }
        // Sampling is serialized per enrollment. Consume the flag before
        // I/O so a concurrent lost reply can request another check.
        if !self.route_check_due.swap(false, Ordering::AcqRel) {
            return true;
        }
        let mut state = self.endpoint.progress();
        let end = Instant::now() + Duration::from_secs(5);
        let ok = self
            .endpoint
            .spawn_for(Mode::Normal)
            .is_ok_and(|mut child| {
                ProcessWorker::exchange(
                    &self.endpoint.shutdown.stopped,
                    false,
                    &mut child,
                    &[],
                    &mut false,
                    end,
                    &mut state,
                )
                .is_ok()
                    && state.status.is_some_and(|s| s.success())
            });
        self.record(Operation::Route, ok);
        if !ok {
            self.route_check_due.store(true, Ordering::Release);
        }
        ok
    }

    fn chunk(&self, frame: Frame) -> Reply {
        let (tx, rx) = mpsc::channel();
        let deadline = frame.deadline;
        let mut exchange = (frame, tx);
        // Lend each session to one caller at a time. A stalled upload must
        // never occupy the pipe needed for another digest or inventory page.
        loop {
            if Instant::now() >= deadline || self.endpoint.revoked() {
                return Err(TransportError::NotSent);
            }
            let idle = self.sessions.lock().unwrap().pop();
            let sender = if let Some(sender) = idle {
                sender
            } else {
                let (sender, requests) = mpsc::sync_channel(1);
                let endpoint = self.endpoint.clone();
                thread::Builder::new()
                    .name("jobs-ssh".into())
                    .spawn(move || endpoint.bulk(requests))
                    .map_err(|_| TransportError::NotSent)?;
                sender
            };
            if let Err(e) = sender.send(exchange) {
                exchange = e.0;
                continue;
            }
            let result = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(|_| TransportError::Lost)?;
            self.sessions.lock().unwrap().push(sender);
            return result;
        }
    }
}

impl Worker for SshWorker {
    fn loss_evidence(&self, hello: AgentRequest) -> Option<LossEvidence> {
        self.endpoint.probe(hello)
    }

    fn call(&self, request: AgentRequest) -> Reply {
        self.run(request, None)
    }

    fn diagnose(&self, request: AgentRequest, info: &mut NodeProbe) -> Reply {
        if !matches!(request.command, AgentCommand::Hello | AgentCommand::Enroll) {
            return Err(TransportError::InvalidFrame);
        }
        self.run(request, Some(info))
    }
}

impl SshWorker {
    fn run(&self, request: AgentRequest, diagnostic: Option<&mut NodeProbe>) -> Reply {
        use AgentCommand::*;
        let end = Instant::now() + budget(&request.command);
        let hello = matches!(request.command, Hello);
        let key = Operation::key(&request.command);
        if key.as_ref().is_some_and(|op| self.delayed(op)) {
            return Err(TransportError::NotSent);
        }
        let mut bytes = serde_json::to_vec(&request).map_err(|_| TransportError::InvalidFrame)?;
        if bytes.len() > MAX_FRAME_BYTES {
            return Err(TransportError::InvalidFrame);
        }
        bytes.push(b'\n');
        let frame = Frame {
            id: request.request_id,
            bytes,
            hello,
            deadline: end,
        };
        let result = match request.command {
            Logs { .. } | ReadOutput { .. } | PutArtifact { .. } | InventoryPage { .. } => {
                self.chunk(frame)
            }
            _ => self.endpoint.one(&frame, diagnostic),
        };
        if result.is_err() {
            self.route_check_due.store(true, Ordering::Release);
        }
        if let Some(key) = key
            && let Some(success) = key.completed(&request.command, &result)
        {
            self.record(key, success);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer() -> Option<(tempfile::TempDir, SshWorker)> {
        use std::os::unix::fs::PermissionsExt;
        // Isolate the SSH override from other tests. Only the child issues calls.
        let dir = tempfile::tempdir().unwrap();
        if std::env::var_os("TRACTI_FIXTURE_BACKOFF").is_none() {
            let fixture = dir.path().join("fixture");
            std::fs::write(
                &fixture,
                r#"#!/usr/bin/python3
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    op = req["command"]
    if op == "inspect":
        caps = dict(worker_id="box", enabled=True, docker=True, pool=dict(cpus=2,memory=4096),
                    reserve=0, allowed_images=[], volumes={}, gpu_devices=[])
        host = dict(free_memory=4096, pressured=False, devices=[])
        reply = dict(inventory=dict(capabilities=caps, evidence=host, containers=[]))
    elif "inventory_page" in op:
        reply = dict(inventory_page=dict(snapshot="a"*64, offset=0, total=1, bytes="YQ=="))
    elif "logs" in op:
        reply = "not_found"
    elif "has_artifact" in op:
        reply = "collected"
    elif "put_artifact" in op:
        reply = dict(artifact=dict(present=True))
    elif next(iter(op.values()))["attempt"]["job"] == 1:
        sys.exit(1)
    elif "stop" in op:
        reply = dict(stopped=dict(attempt=dict(job=1, number=1), execution="unknown", oom_evidence="unknown"))
    elif "fence" in op:
        reply = dict(fenced=dict(attempt=op["fence"]["attempt"], digest="b"*64,
                                 execution="unknown", oom_evidence="unknown"))
    else:
        reply = dict(artifact=dict(present=False))
    print(json.dumps(dict(protocol=1, request_id=req["request_id"], reply=reply)), flush=True)
"#,
            )
            .unwrap();
            std::fs::set_permissions(&fixture, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert!(
                Command::new(std::env::current_exe().unwrap())
                    .env("TRACTI_SSH", &fixture)
                    .env("TRACTI_FIXTURE_BACKOFF", &fixture)
                    .args(["--exact", std::thread::current().name().unwrap()])
                    .status()
                    .unwrap()
                    .success()
            );
            return None;
        }
        assert_eq!(
            std::env::var_os("TRACTI_SSH"),
            std::env::var_os("TRACTI_FIXTURE_BACKOFF")
        );
        let key = dir.path().join(KEY);
        std::fs::write(&key, b"synthetic").unwrap();
        std::fs::set_permissions(key, std::fs::Permissions::from_mode(0o600)).unwrap();
        let worker = SshWorker::new(dir.path(), "user@box", Arc::default(), None);
        *worker.retry_time.lock().unwrap() = Some(Instant::now());
        Some((dir, worker))
    }

    fn send(worker: &SshWorker, command: AgentCommand) -> Result<AgentReply, TransportError> {
        worker
            .call(AgentRequest {
                protocol: JOBS_AGENT_PROTOCOL,
                controller_id: "owner".into(),
                worker_id: Some("box".into()),
                request_id: 42,
                command,
            })
            .map(|r| r.reply)
    }

    #[test]
    fn maintenance_backoff_leaves_inspect_and_pages_available() {
        let Some((_dir, worker)) = peer() else { return };
        let call = |cmd| send(&worker, cmd);
        let attempt = AttemptId {
            job: JobId(1),
            number: 1,
        };
        let digest = "a".repeat(64);
        for failed in [
            AgentCommand::Collect {
                attempt,
                digest: digest.clone(),
            },
            AgentCommand::Stop {
                attempt,
                digest: digest.clone(),
                grace_period: 0,
            },
            AgentCommand::Fence {
                attempt,
                digest: digest.clone(),
                grace_period: 0,
            },
        ] {
            assert_eq!(call(failed.clone()), Err(TransportError::Lost));
            let sample = call(AgentCommand::Inspect);
            assert!(
                matches!(sample, Ok(AgentReply::Inventory(_))),
                "{failed:?}: {sample:?}"
            );
            assert!(matches!(
                call(AgentCommand::InventoryPage {
                    snapshot: digest.clone(),
                    offset: 0
                }),
                Ok(AgentReply::InventoryPage { .. })
            ));
            assert_eq!(call(failed), Err(TransportError::NotSent));
        }
    }

    #[test]
    fn unexpected_replies_delay_only_the_failed_operation() {
        let Some((_dir, worker)) = peer() else { return };
        assert!(worker.check_route());
        let call = |cmd| send(&worker, cmd);
        let attempt = AttemptId {
            job: JobId(2),
            number: 1,
        };
        let digest = "a".repeat(64);
        for command in [
            AgentCommand::Stop {
                attempt,
                digest: digest.clone(),
                grace_period: 0,
            },
            AgentCommand::Fence {
                attempt,
                digest: digest.clone(),
                grace_period: 0,
            },
            AgentCommand::Collect {
                attempt,
                digest: digest.clone(),
            },
            AgentCommand::HasArtifact { sha256: digest },
            AgentCommand::PutArtifact {
                sha256: "c".repeat(64),
                bytes: vec![1],
                offset: 0,
                last: false,
            },
        ] {
            call(command.clone()).unwrap();
            assert_eq!(
                call(command.clone()),
                Err(TransportError::NotSent),
                "{command:?}"
            );
            assert!(!worker.route_check_due.load(Ordering::Acquire));
            assert!(matches!(
                call(AgentCommand::Inspect),
                Ok(AgentReply::Inventory(_))
            ));
        }
        for _ in 0..2 {
            assert_eq!(
                call(AgentCommand::Logs {
                    attempt,
                    offset: 0,
                    limit: 1
                }),
                Ok(AgentReply::NotFound)
            );
        }
    }

    #[test]
    fn multiple_frames_in_a_reused_session_are_rejected() {
        let mut child = Arc::new(JobShutdown::default())
            .spawn(
                Command::new("/usr/bin/python3")
                    .arg("-c")
                    .arg("import os,sys; sys.stdin.readline(); os.write(1,b'{}\\n{}\\n')")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped()),
            )
            .unwrap();
        let error = ProcessWorker::exchange(
            &AtomicBool::new(false),
            true,
            &mut child,
            b"{}\n",
            &mut false,
            Instant::now() + Duration::from_secs(600),
            &mut ExchangeState::default(),
        )
        .unwrap_err();
        drop(child);
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn refused_pipe_before_first_byte_and_shutdown_after_delivery_are_distinct() {
        for refused in [true, false] {
            let script = if refused {
                "import os,time; os.close(0); print('!',flush=True); time.sleep(600)"
            } else {
                "import sys,time; assert sys.stdin.readline()=='{}\\n'; print('!',flush=True); time.sleep(600)"
            };
            let mut child = Arc::new(JobShutdown::default())
                .spawn(
                    Command::new("/usr/bin/python3")
                        .arg("-c")
                        .arg(script)
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped()),
                )
                .unwrap();
            let mut written = false;
            if !refused {
                child.stdin.as_mut().unwrap().write_all(b"{}\n").unwrap();
                written = true;
            }
            let mut marker = [0; 2];
            child
                .stdout
                .as_mut()
                .unwrap()
                .read_exact(&mut marker)
                .unwrap();
            assert_eq!(&marker, b"!\n");
            let deadline = if refused {
                Instant::now() + Duration::from_secs(600)
            } else {
                Instant::now()
            };
            let error = ProcessWorker::exchange(
                &AtomicBool::new(false),
                false,
                &mut child,
                b"{}\n",
                &mut written,
                deadline,
                &mut ExchangeState::default(),
            )
            .unwrap_err();
            drop(child);
            assert_eq!(written, !refused);
            assert_eq!(
                error.kind(),
                if refused {
                    io::ErrorKind::BrokenPipe
                } else {
                    io::ErrorKind::TimedOut
                }
            );
        }
    }

    #[test]
    fn revocation_between_writes_stops_the_same_frame() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::store::Store::open(dir.path(), "controller").unwrap();
        let mut node = JobNode {
            capacity: None,
            reserved: None,
            fence_pending: false,
            name: "box".into(),
            worker_id: "same".into(),
            ssh: "user@box".into(),
            generation: 1,
            command: None,
            probe: None,
            draining: false,
            last_contact: None,
            blocked: None,
        };
        store.tx(|db| db.put_node(&node)).unwrap();
        let lease = Lease(store.clone(), node.clone());
        let state = ExchangeState {
            lease: Some(&lease),
            ..Default::default()
        };
        let (mut reader, mut writer) = io::pipe().unwrap();
        fcntl_setfl(&writer, OFlags::NONBLOCK).unwrap();
        let frame = vec![42; MAX_FRAME_BYTES];
        let n = state.write(|| writer.write(&frame)).unwrap();
        assert!(n > 0 && n < frame.len());
        let other = crate::store::Store::open(dir.path(), "controller").unwrap();
        node.generation += 1;
        other
            .tx(|db| {
                db.remove_node("box")?;
                db.put_node(&node)
            })
            .unwrap();
        let mut first = vec![0; n];
        reader.read_exact(&mut first).unwrap();
        assert_eq!(first, &frame[..n]);
        assert_eq!(
            state
                .write(|| writer.write(&frame[n..]))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotConnected
        );
        drop(writer);
        assert_eq!(reader.read(&mut first).unwrap(), 0);
    }

    #[test]
    fn delayed_previous_reply_cannot_advance_the_next_frame() {
        // The peer emits the extra copy only after it sees request two.
        let mut child = Arc::new(JobShutdown::default())
            .spawn(
                Command::new("/usr/bin/python3")
                    .args([
                        "-c",
                        r#"
import sys
first=sys.stdin.buffer.readline()
sys.stdout.buffer.write(first)
sys.stdout.buffer.flush()
assert sys.stdin.buffer.readline()
sys.stdout.buffer.write(first)
sys.stdout.buffer.flush()
"#,
                    ])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped()),
            )
            .unwrap();
        for id in 1..=2 {
            let mut bytes = serde_json::to_vec(&AgentResponse {
                worker_now: None,
                protocol: JOBS_AGENT_PROTOCOL,
                request_id: id,
                reply: AgentReply::Enrolled,
            })
            .unwrap();
            bytes.push(b'\n');
            let frame = Frame {
                bytes,
                id,
                hello: false,
                deadline: Instant::now() + Duration::from_secs(600),
            };
            let reply = ProcessWorker::exchange(
                &AtomicBool::new(false),
                true,
                &mut child,
                &frame.bytes,
                &mut false,
                frame.deadline,
                &mut ExchangeState::default(),
            )
            .unwrap();
            if id == 1 {
                assert!(frame.decode(reply).is_ok());
            } else {
                assert_eq!(frame.decode(reply), Err(TransportError::Lost));
            }
        }
        drop(child);
    }
}
