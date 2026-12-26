//! A single exchange makes lost responses distinct from authoritative refusals.
use crate::{
    Held,
    admission::validate_reservation,
    input::{digest, sha256, valid_digest},
};
use chrono::{DateTime, Utc};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    hash::{BuildHasher, RandomState},
    sync::{Arc, Mutex},
};
use tracti_model::jobs::*;

pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportError {
    Unreachable,
    /// Transport setup failed or stopped before any request bytes left.
    /// This is not evidence for a forced loss.
    NotSent,
    Lost,
    InvalidFrame,
}

pub trait Worker: Send + Sync {
    fn call(&self, request: AgentRequest) -> Result<AgentResponse, TransportError>;
    /// Owner-initiated Hello or Enroll only. Diagnostics can never serve as
    /// proof of non-delivery or as evidence for forced loss.
    fn diagnose(
        &self,
        request: AgentRequest,
        _: &mut NodeProbe,
    ) -> Result<AgentResponse, TransportError> {
        self.call(request)
    }
    fn loss_evidence(&self, hello: AgentRequest) -> Option<LossEvidence> {
        self.unreachable(hello)
            .then_some(LossEvidence::TransportUnreachable)
    }
    /// A dedicated fresh probe is independent of launch delivery classification.
    fn unreachable(&self, hello: AgentRequest) -> bool {
        matches!(self.call(hello), Err(TransportError::Unreachable))
    }
}

pub(crate) fn check_frame(value: &impl serde::Serialize) -> Result<(), TransportError> {
    match serde_json::to_vec(value) {
        Ok(bytes) if bytes.len() <= MAX_FRAME_BYTES => Ok(()),
        _ => Err(TransportError::InvalidFrame),
    }
}

#[derive(Debug, Clone, Copy)]
pub enum LaunchFault {
    LoseBefore,
    LoseAfterCreate,
    LoseAfter,
    Delay,
    FastExit(i32),
}

pub struct FakeWorker {
    now: Clock,
    state: Mutex<Local>,
}

struct Local {
    online: bool,
    inventories: VecDeque<(String, Vec<u8>)>,
    controller: Option<String>,
    caps: Capabilities,
    live: AdmissionEvidence,
    faults: VecDeque<LaunchFault>,
    delayed: VecDeque<Launch>,
    containers: BTreeMap<AttemptId, Container>,
    // Survives disappearance/collection of a container. Never recreate an
    // accepted attempt. Stop also fences launches that have not arrived yet.
    accepted: BTreeMap<AttemptId, String>,
    retired: BTreeMap<AttemptId, Container>,
    starts: usize,
    unresolved: BTreeMap<AttemptId, Reservation>,
    fenced: BTreeSet<AttemptId>,
    secret_jobs: BTreeSet<JobId>,
    logs: BTreeMap<AttemptId, Vec<u8>>,
    outputs: BTreeMap<JobId, BTreeMap<OutputPath, Vec<u8>>>,
    artifacts: BTreeSet<String>,
    uploads: BTreeMap<String, Vec<u8>>,
    lose_stop: bool,
}

impl FakeWorker {
    pub fn new(policy: WorkerPolicy, live: AdmissionEvidence, now: Clock) -> Self {
        // A random routing identity for this fake's lifetime, independent
        // of its controller, route and injected clock.
        let random = RandomState::new();
        let caps = Capabilities {
            enrolled: None,
            nvidia_registered: None,
            worker_id: format!("{:016x}{:016x}", random.hash_one(0u8), random.hash_one(1u8)),
            enabled: policy.enabled,
            docker: true,
            pool: policy.pool,
            reserve: policy.reserve,
            gpu_devices: policy.gpu_devices,
            allowed_images: policy.allowed_images,
            volumes: policy
                .volumes
                .into_iter()
                .map(|(name, volume)| (name, volume.read_only))
                .collect(),
        };
        Self {
            now,
            state: Mutex::new(Local {
                online: true,
                inventories: VecDeque::new(),
                controller: None,
                caps,
                live,
                faults: VecDeque::new(),
                delayed: VecDeque::new(),
                containers: BTreeMap::new(),
                accepted: BTreeMap::new(),
                retired: BTreeMap::new(),
                starts: 0,
                unresolved: BTreeMap::new(),
                fenced: BTreeSet::new(),
                secret_jobs: BTreeSet::new(),
                logs: BTreeMap::new(),
                outputs: BTreeMap::new(),
                artifacts: BTreeSet::new(),
                uploads: BTreeMap::new(),
                lose_stop: false,
            }),
        }
    }

    pub fn worker_id(&self) -> String {
        self.state.lock().unwrap().caps.worker_id.clone()
    }

    pub fn next_launch(&self, fault: LaunchFault) {
        self.state.lock().unwrap().faults.push_back(fault);
    }

    pub fn deliver_delayed(&self) -> Option<AgentReply> {
        let mut state = self.state.lock().unwrap();
        let launch = state.delayed.pop_front()?;
        Some(state.launch(launch, Some((self.now)())))
    }

    pub fn set_online(&self, online: bool) {
        self.state.lock().unwrap().online = online;
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.state.lock().unwrap().caps.enabled = enabled;
    }

    pub fn set_evidence(&self, evidence: AdmissionEvidence) {
        self.state.lock().unwrap().live = evidence;
    }

    pub fn set_resident(&self, id: AttemptId, bytes: u64) {
        self.state
            .lock()
            .unwrap()
            .containers
            .get_mut(&id)
            .unwrap()
            .resident = Some(bytes);
    }

    pub fn lose_next_stop_reply(&self) {
        self.state.lock().unwrap().lose_stop = true;
    }

    pub fn finish(&self, id: AttemptId, code: i32) {
        let mut state = self.state.lock().unwrap();
        state.unresolved.remove(&id);
        state
            .containers
            .get_mut(&id)
            .unwrap()
            .exit
            .get_or_insert(ExitStatus {
                code,
                oom: false,
                oom_evidence: OomEvidence::Unknown,
                finished_at: (self.now)(),
            });
    }

    pub fn vanish(&self, id: AttemptId) {
        let mut state = self.state.lock().unwrap();
        if let Some(c) = state.containers.remove(&id) {
            state.retired.insert(id, c);
        }
    }

    pub fn set_logs(&self, id: AttemptId, data: Vec<u8>) {
        self.state.lock().unwrap().logs.insert(id, data);
    }

    pub fn set_output(&self, id: AttemptId, path: &str, data: Vec<u8>) {
        let path = OutputPath::try_from(path.to_owned()).expect("invalid fake output path");
        self.state
            .lock()
            .unwrap()
            .outputs
            .entry(id.job)
            .or_default()
            .insert(path, data);
    }

    pub fn starts(&self) -> usize {
        self.state.lock().unwrap().starts
    }
}

impl Worker for FakeWorker {
    fn call(&self, request: AgentRequest) -> Result<AgentResponse, TransportError> {
        check_frame(&request)?;
        let now = (self.now)();
        let mut state = self.state.lock().unwrap();
        if !state.online {
            return Err(TransportError::Unreachable);
        }
        let correct_target = match &request.worker_id {
            Some(id) => id == &state.caps.worker_id,
            None => matches!(request.command, AgentCommand::Hello),
        };
        let reply = if request.protocol != JOBS_AGENT_PROTOCOL || !correct_target {
            AgentReply::Refused(PendingReason::ProtocolMismatch)
        } else if request.controller_id.trim().is_empty()
            || state
                .controller
                .as_ref()
                .is_some_and(|c| c != &request.controller_id)
        {
            AgentReply::Refused(PendingReason::ControllerMismatch)
        } else {
            match request.command {
                AgentCommand::Hello => AgentReply::Hello(state.caps.clone()),
                AgentCommand::Enroll if !state.caps.enabled => {
                    AgentReply::Refused(PendingReason::Disabled)
                }
                AgentCommand::Enroll => {
                    state.controller = Some(request.controller_id);
                    AgentReply::Enrolled
                }
                _ if state.controller.is_none() => {
                    AgentReply::Refused(PendingReason::ControllerMismatch)
                }
                command => state.execute(command, now)?,
            }
        };
        let response = AgentResponse {
            protocol: JOBS_AGENT_PROTOCOL,
            request_id: request.request_id,
            worker_now: reply_clock(&reply, &*self.now),
            reply,
        };
        check_frame(&response)?;
        Ok(response)
    }
}

pub(crate) fn reply_clock(
    reply: &AgentReply,
    now: impl FnOnce() -> DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    matches!(
        reply,
        AgentReply::Launched { .. }
            | AgentReply::Inventory(_)
            | AgentReply::InventoryPage { .. }
            | AgentReply::Observed(_)
            | AgentReply::Stopped { .. }
            | AgentReply::Fenced { .. }
    )
    .then(now)
}

fn chunk(data: &[u8], offset: u64, limit: u32) -> Option<LogChunk> {
    let tail = data.get(usize::try_from(offset).ok()?..)?;
    let len = tail.len().min(limit as usize);
    Some(LogChunk {
        total: Some(data.len() as u64),
        bytes: tail[..len].to_vec(),
        next_offset: offset + len as u64,
        eof: len == tail.len(),
    })
}

impl Local {
    fn execute(
        &mut self,
        command: AgentCommand,
        now: DateTime<Utc>,
    ) -> Result<AgentReply, TransportError> {
        use AgentCommand::*;
        Ok(match command {
            Inspect => crate::inventory::reply(
                Inventory {
                    capabilities: self.caps.clone(),
                    evidence: self.live.clone(),
                    containers: self.containers.values().cloned().collect(),
                },
                |key, bytes| {
                    self.inventories.push_front((key, bytes));
                    self.inventories.truncate(crate::inventory::KEEP);
                    Ok(())
                },
            )
            .map_err(|_| TransportError::InvalidFrame)?,
            InventoryPage { snapshot, offset } => {
                let Some((_, bytes)) = self.inventories.iter().find(|(k, _)| k == &snapshot) else {
                    return Ok(AgentReply::NotFound);
                };
                crate::inventory::page(snapshot, offset, std::io::Cursor::new(bytes))
                    .unwrap_or(AgentReply::Invalid)
            }
            Launch(launch) => {
                let fault = self.faults.pop_front();
                match fault {
                    Some(LaunchFault::LoseBefore) => return Err(TransportError::Lost),
                    Some(LaunchFault::Delay) => {
                        self.delayed.push_back(*launch);
                        return Err(TransportError::Lost);
                    }
                    _ => {}
                }
                let start = !matches!(fault, Some(LaunchFault::LoseAfterCreate));
                let mut reply = self.launch(*launch, start.then_some(now));
                if !start || matches!(fault, Some(LaunchFault::LoseAfter)) {
                    return Err(TransportError::Lost);
                }
                if let (Some(LaunchFault::FastExit(code)), AgentReply::Launched { container, .. }) =
                    (fault, &mut reply)
                {
                    container.exit = Some(ExitStatus {
                        code,
                        oom: false,
                        oom_evidence: OomEvidence::Unknown,
                        finished_at: now,
                    });
                    self.unresolved.remove(&container.attempt);
                    self.containers.insert(container.attempt, container.clone());
                }
                reply
            }
            Wait {
                attempt,
                timeout_ms,
            } if timeout_ms <= MAX_WAIT_MS => self
                .containers
                .get(&attempt)
                .cloned()
                .map_or(AgentReply::NotFound, AgentReply::Observed),
            Stop {
                attempt,
                digest,
                grace_period,
            } if grace_period <= MAX_GRACE_SECONDS => self.stop(attempt, digest, now, false)?,
            Fence {
                attempt,
                digest,
                grace_period,
            } if grace_period <= MAX_GRACE_SECONDS => self.stop(attempt, digest, now, true)?,
            Logs {
                attempt,
                offset,
                limit,
            } if (1..=MAX_CHUNK_BYTES).contains(&limit) => {
                if !self.containers.contains_key(&attempt) {
                    return Ok(AgentReply::NotFound);
                }
                let data = self.logs.get(&attempt).map_or(&[][..], Vec::as_slice);
                let mut part = chunk(data, offset, limit).unwrap_or_else(|| LogChunk {
                    total: Some(data.len() as u64),
                    bytes: Vec::new(),
                    next_offset: offset,
                    eof: true,
                });
                if self.secret_jobs.contains(&attempt.job) {
                    part.total = None;
                }
                AgentReply::Logs(part)
            }
            OutputManifest { attempt } => {
                if !self.containers.contains_key(&attempt) {
                    return Ok(AgentReply::NotFound);
                }
                let mut list = crate::manifest::Listing::new(attempt);
                for (path, data) in self.outputs.get(&attempt.job).into_iter().flatten() {
                    if !list.visit()
                        || !list
                            .add(path.clone(), data.len() as u64, || Ok(sha256(data)))
                            .map_err(|_| TransportError::InvalidFrame)?
                    {
                        break;
                    }
                }
                list.finish()
            }
            ReadOutput {
                attempt,
                path,
                offset,
                limit,
            } if (1..=MAX_CHUNK_BYTES).contains(&limit) => {
                if !self.containers.contains_key(&attempt) {
                    return Ok(AgentReply::NotFound);
                }
                let Some(data) = self
                    .outputs
                    .get(&attempt.job)
                    .and_then(|files| files.get(&path))
                else {
                    return Ok(AgentReply::NotFound);
                };
                chunk(data, offset, limit).map_or(AgentReply::Invalid, |part| {
                    AgentReply::OutputChunk(OutputChunk {
                        bytes: part.bytes,
                        next_offset: part.next_offset,
                        eof: part.eof,
                    })
                })
            }
            HasArtifact { sha256 } if valid_digest(&sha256) => AgentReply::Artifact {
                present: self.artifacts.contains(&sha256),
            },
            PutArtifact {
                sha256: hash,
                offset,
                bytes,
                last,
            } if valid_digest(&hash)
                && bytes.len() <= MAX_CHUNK_BYTES as usize
                && offset.saturating_add(bytes.len() as u64) <= MAX_ARTIFACT_BYTES =>
            {
                let data = self.uploads.entry(hash.clone()).or_default();
                if offset == 0 {
                    data.clear();
                }
                if offset != data.len() as u64 {
                    return Ok(AgentReply::Invalid);
                }
                data.extend(bytes);
                if last {
                    let data = self.uploads.remove(&hash).unwrap();
                    if sha256(&data) != hash {
                        return Ok(AgentReply::Invalid);
                    }
                    self.artifacts.insert(hash);
                }
                AgentReply::Artifact { present: last }
            }
            Collect { attempt, digest } => {
                if let Some(c) = self.containers.get(&attempt) {
                    if c.digest != digest || c.exit.is_none() {
                        return Ok(AgentReply::Invalid);
                    }
                } else if self.unresolved.contains_key(&attempt) || !self.fenced.contains(&attempt)
                {
                    return Ok(AgentReply::NotFound);
                } else if !valid_digest(&digest)
                    || self.accepted.get(&attempt).is_some_and(|d| *d != digest)
                {
                    return Ok(AgentReply::Invalid);
                }
                if let Some(c) = self.containers.remove(&attempt) {
                    self.retired.insert(attempt, c);
                }
                self.logs.remove(&attempt);
                self.unresolved.remove(&attempt);
                if !self
                    .containers
                    .keys()
                    .chain(self.unresolved.keys())
                    .any(|id| id.job == attempt.job)
                {
                    self.outputs.remove(&attempt.job);
                }
                AgentReply::Collected
            }
            _ => AgentReply::Invalid,
        })
    }

    fn stop(
        &mut self,
        attempt: AttemptId,
        digest: String,
        now: DateTime<Utc>,
        resolve: bool,
    ) -> Result<AgentReply, TransportError> {
        match self.containers.get_mut(&attempt) {
            Some(c) if c.digest == digest && c.started_at.is_none() => {
                self.containers.remove(&attempt);
            }
            Some(c) if c.digest == digest => {
                c.exit.get_or_insert(ExitStatus {
                    code: 143,
                    oom: false,
                    oom_evidence: OomEvidence::Unknown,
                    finished_at: now,
                });
            }
            None if valid_digest(&digest)
                && self
                    .accepted
                    .get(&attempt)
                    .is_none_or(|known| known == &digest) => {}
            _ => return Ok(AgentReply::Refused(PendingReason::InventoryConflict)),
        };
        self.unresolved.remove(&attempt);
        self.fenced.insert(attempt);
        if std::mem::take(&mut self.lose_stop) {
            return Err(TransportError::Lost);
        }
        let c = self
            .containers
            .get(&attempt)
            .or_else(|| self.retired.get(&attempt));
        let started_at = c.and_then(|c| c.started_at);
        let exit = c.and_then(|c| c.exit.clone());
        let execution = if started_at.is_some() || exit.is_some() {
            Execution::Started
        } else {
            Execution::NeverStarted
        };
        let oom_evidence = exit.as_ref().map(|e| e.oom_evidence).unwrap_or_default();
        if resolve {
            Ok(AgentReply::Fenced {
                execution,
                oom_evidence,
                started_at,
                attempt,
                digest,
                exit,
            })
        } else {
            Ok(AgentReply::Stopped {
                execution,
                oom_evidence,
                attempt,
                started_at,
                exit,
            })
        }
    }

    fn launch(&mut self, launch: Launch, started_at: Option<DateTime<Utc>>) -> AgentReply {
        let Launch {
            attempt,
            resolved,
            reservation,
        } = launch;
        let evidence = self.live.clone();
        if let Some(c) = self.containers.get(&attempt)
            && c.digest == resolved.digest
            && c.reservation == reservation
        {
            return AgentReply::Launched {
                container: c.clone(),
                evidence,
            };
        }
        if self.accepted.contains_key(&attempt) || !self.fenced.insert(attempt) {
            return AgentReply::Refused(PendingReason::InventoryConflict);
        }
        if self.accepted.iter().any(|(id, digest)| {
            id.job == attempt.job
                && (digest != &resolved.digest || self.unresolved.contains_key(id))
        }) {
            return AgentReply::Refused(PendingReason::InventoryConflict);
        }
        if !self.caps.enabled {
            return AgentReply::Refused(PendingReason::Disabled);
        }
        let spec = &resolved.spec;
        if spec.validate().is_err()
            || digest(spec, &resolved.artifact).as_ref() != Ok(&resolved.digest)
            || (spec.source.mode == SourceMode::None) != resolved.artifact.is_none()
        {
            return AgentReply::Invalid;
        }
        if resolved
            .artifact
            .as_ref()
            .is_some_and(|a| !self.artifacts.contains(&a.sha256))
        {
            return AgentReply::Refused(PendingReason::ArtifactMissing);
        }
        let held = self
            .unresolved
            .iter()
            .map(|(id, reservation)| Held {
                reservation,
                resident: self.containers.get(id).and_then(|c| c.resident),
            })
            .collect::<Vec<_>>();
        if let Err(reason) = validate_reservation(spec, &reservation, &self.caps, &evidence, &held)
        {
            return AgentReply::Refused(reason);
        }
        let container = Container {
            attempt,
            name: attempt.container_name(),
            digest: resolved.digest,
            reservation,
            resident: None,
            unconfirmed_status: None,
            started_at,
            exit: None,
        };
        if !spec.secrets.is_empty() {
            self.secret_jobs.insert(attempt.job);
        }
        self.accepted.insert(attempt, container.digest.clone());
        self.unresolved
            .insert(attempt, container.reservation.clone());
        if started_at.is_some() {
            self.starts += 1;
        }
        self.containers.insert(attempt, container.clone());
        AgentReply::Launched {
            container,
            evidence,
        }
    }
}
