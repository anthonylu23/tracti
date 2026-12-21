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
}

impl Endpoint {
    fn spawn(&self) -> Result<Child, TransportError> {
        if !valid(&self.destination)
            || !private_key(&self.identity)
            || self.shutdown.load(Ordering::Acquire)
        {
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
        ) {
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
        while let Ok((frame, tx)) = rx.recv_timeout(IDLE) {
            if self.shutdown.load(Ordering::Acquire) {
                break;
            }
            // Only the three idempotent operations below get here. On
            // loss retry exactly the same bytes, including the offset.
            let mut result = Err(TransportError::NotSent);
            for _ in 0..2 {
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
                    Instant::now() + frame.timeout,
                )
                .map_err(|_| TransportError::Lost)
                .and_then(|bytes| frame.decode(bytes));
                if result.is_ok() {
                    break;
                }
                terminate(session.take().unwrap());
            }
            let _ = tx.send(result);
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
    timeout: Duration,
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
    pub(crate) fn new(dir: &Path, destination: &str, shutdown: Arc<AtomicBool>) -> Self {
        Self {
            endpoint: Endpoint {
                destination: destination.into(),
                identity: dir.join(KEY),
                shutdown,
            },
            session: Mutex::default(),
            failures: Mutex::new((0, Instant::now())),
        }
    }

    fn chunk(&self, frame: Frame) -> Reply {
        let (tx, rx) = mpsc::channel();
        let mut exchange = (frame, tx);
        let mut slot = self.session.lock().unwrap();
        if let Some(sender) = slot.as_ref() {
            match sender.send(exchange) {
                Ok(()) => {
                    drop(slot);
                    return rx.recv().unwrap_or(Err(TransportError::Lost));
                }
                Err(e) => exchange = e.0, // idle session closed before accepting
            }
        }
        let (sender, requests) = mpsc::sync_channel(0);
        let endpoint = self.endpoint.clone();
        thread::Builder::new()
            .name("jobs-ssh".into())
            .spawn(move || endpoint.bulk(requests))
            .map_err(|_| TransportError::NotSent)?;
        sender.send(exchange).map_err(|_| TransportError::NotSent)?;
        *slot = Some(sender);
        drop(slot);
        rx.recv().unwrap_or(Err(TransportError::Lost))
    }
}

impl Worker for SshWorker {
    fn call(&self, request: AgentRequest) -> Reply {
        use AgentCommand::*;
        let hello = matches!(request.command, Hello);
        if !hello && Instant::now() < self.failures.lock().unwrap().1 {
            return Err(TransportError::NotSent);
        }
        let mut bytes = serde_json::to_vec(&request).map_err(|_| TransportError::InvalidFrame)?;
        if bytes.len() > MAX_FRAME_BYTES {
            return Err(TransportError::InvalidFrame);
        }
        bytes.push(b'\n');
        let timeout = budget(&request.command);
        let frame = Frame {
            id: request.request_id,
            bytes,
            hello,
            deadline: Instant::now() + timeout,
            timeout,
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
