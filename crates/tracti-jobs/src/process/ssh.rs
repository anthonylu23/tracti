//! Dedicated OpenSSH transport. Only replayable chunks share a connection.
use super::*;
use std::{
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
    shutdown: Arc<AtomicBool>,
    lease: Option<Lease>,
}

impl Endpoint {
    fn revoked(&self) -> bool {
        self.shutdown.load(Ordering::Acquire) || self.lease.as_ref().is_some_and(|l| !l.current())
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
        if !valid(&self.destination) || !private_key(&self.identity) || self.revoked() {
            return Err(TransportError::NotSent);
        }
        let program = std::env::var_os("TRACTI_SSH").unwrap_or_else(|| "ssh".into());
        Command::new(program)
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
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            // Missing local program or identity does not prove a remote
            // worker is down. Never authorize forced loss on this evidence.
            .spawn()
            .map_err(|_| TransportError::NotSent)
    }

    fn one(&self, frame: &Frame) -> Reply {
        let mut child = self.spawn()?;
        let mut written = false;
        match ProcessWorker::exchange(
            &self.shutdown,
            false,
            &mut child,
            &frame.bytes,
            &mut written,
            frame.deadline,
            &mut self.progress(),
        ) {
            Ok(_) if self.revoked() => Err(TransportError::Lost),
            Ok(bytes) => frame.decode(bytes),
            Err(_) => {
                terminate(child);
                Err(if written {
                    TransportError::Lost
                } else {
                    TransportError::NotSent
                })
            }
        }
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
            // Only the three idempotent operations below get here. On
            // loss retry exactly the same bytes, including the offset.
            let mut result = Err(TransportError::NotSent);
            for _ in 0..2 {
                if Instant::now() >= frame.deadline || self.revoked() {
                    break;
                }
                if count == MAX_REQUESTS {
                    if let Some(child) = session.take() {
                        terminate(child);
                    }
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
                    &self.shutdown,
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
                terminate(session.take().unwrap());
            }
            if self.revoked() {
                break;
            }
            let _ = tx.send(result);
            idle = Instant::now() + IDLE;
        }
        if let Some(child) = session {
            terminate(child);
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

pub(crate) struct SshWorker {
    endpoint: Endpoint,
    session: Mutex<Option<mpsc::SyncSender<Exchange>>>,
    failures: Mutex<(u32, Instant)>,
}

impl SshWorker {
    pub(crate) fn new(
        dir: &Path,
        destination: &str,
        shutdown: Arc<AtomicBool>,
        lease: Option<Lease>,
    ) -> Self {
        Self {
            endpoint: Endpoint {
                destination: destination.into(),
                identity: dir.join(KEY),
                shutdown,
                lease,
            },
            session: Mutex::default(),
            failures: Mutex::new((0, Instant::now())),
        }
    }

    fn chunk(&self, frame: Frame) -> Reply {
        let (tx, rx) = mpsc::channel();
        let deadline = frame.deadline;
        let mut exchange = (frame, tx);
        loop {
            if Instant::now() >= deadline || self.endpoint.revoked() {
                return Err(TransportError::NotSent);
            }
            let mut slot = self.session.lock().unwrap();
            if slot.is_none() {
                let (sender, requests) = mpsc::sync_channel(8);
                let endpoint = self.endpoint.clone();
                thread::Builder::new()
                    .name("jobs-ssh".into())
                    .spawn(move || endpoint.bulk(requests))
                    .map_err(|_| TransportError::NotSent)?;
                *slot = Some(sender);
            }
            match slot.as_ref().unwrap().try_send(exchange) {
                Ok(()) => break,
                Err(mpsc::TrySendError::Disconnected(e)) => {
                    *slot = None;
                    exchange = e;
                }
                Err(mpsc::TrySendError::Full(e)) => {
                    exchange = e;
                    drop(slot);
                    thread::sleep(Duration::from_millis(2));
                }
            }
        }
        rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or(Err(TransportError::Lost))
    }
}

impl Worker for SshWorker {
    fn unreachable(&self, hello: AgentRequest) -> bool {
        // Only a fresh SSH connection failure or timeout without any
        // response qualifies. Never infer this from a failed launch.
        let end = Instant::now() + Duration::from_secs(15);
        let Ok(mut data) = serde_json::to_vec(&hello) else {
            return false;
        };
        data.push(b'\n');
        let Ok(mut child) = self.endpoint.spawn() else {
            return false;
        };
        let mut state = self.endpoint.progress();
        state.probe = true;
        let mut sent = false;
        let result = ProcessWorker::exchange(
            &self.endpoint.shutdown,
            false,
            &mut child,
            &data,
            &mut sent,
            end,
            &mut state,
        );
        let timeout = result
            .as_ref()
            .is_err_and(|e| e.kind() == io::ErrorKind::TimedOut)
            && state.expired(end);
        if result.is_err() {
            terminate(child)
        }
        !state.response && !self.endpoint.revoked() && (timeout || state.exit == Some(255))
    }

    fn call(&self, request: AgentRequest) -> Reply {
        use AgentCommand::*;
        let end = Instant::now() + budget(&request.command);
        let hello = matches!(request.command, Hello);
        if !hello && Instant::now() < self.failures.lock().unwrap().1 {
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
            Logs { .. } | ReadOutput { .. } | PutArtifact { .. } => self.chunk(frame),
            _ => self.endpoint.one(&frame),
        };
        let mut failures = self.failures.lock().unwrap();
        if result.is_err() {
            let delay = (1u64 << failures.0.min(5)).min(30);
            *failures = (
                failures.0.saturating_add(1),
                Instant::now() + Duration::from_secs(delay),
            );
        } else {
            *failures = (0, Instant::now());
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiple_frames_in_a_reused_session_are_rejected() {
        let mut child = Command::new("/usr/bin/python3")
            .arg("-c")
            .arg("import os,sys; sys.stdin.readline(); os.write(1,b'{}\\n{}\\n')")
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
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
        terminate(child);
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn refused_pipe_before_first_byte_and_shutdown_after_delivery_are_distinct() {
        for refused in [true, false] {
            let mut child=Command::new("/usr/bin/python3")
                .arg("-c").arg(if refused {
                    "import os,time; os.close(0); print('!',flush=True); time.sleep(600)"
                } else {
                    "import sys,time; assert sys.stdin.readline()=='{}\\n'; print('!',flush=True); time.sleep(600)"
                })
                .process_group(0).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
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
            terminate(child);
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
}
