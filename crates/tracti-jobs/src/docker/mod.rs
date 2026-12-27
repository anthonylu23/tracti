//! Linux, CPU-only worker. Each request reopens the state under a process
//! lock and rereads policy. No controller-provided local paths or flags.
mod artifacts;
mod cli;
mod evidence;
mod files;
mod journal;
pub(crate) mod process;

use crate::host::Settings;
use crate::{
    Held, TransportError, Worker,
    admission::validate_reservation,
    input::{digest, valid_digest},
    worker::check_frame,
};
use anyhow::{Context, Result, ensure};
use cli::Cli;
use journal::{Journal, Protection, Record, Run};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs::{self, File},
    io::ErrorKind,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tracti_model::jobs::*;

type Resident = dyn Fn(u32, &str) -> Option<u64> + Send + Sync;

pub struct DockerWorker {
    root: PathBuf,
    config: PathBuf,
    docker: OsString,
    getent: OsString,
    resident: Box<Resident>,
    devices: fn(Option<bool>) -> Vec<GpuEvidence>,
    log_window: Option<std::sync::Mutex<Option<LogWindow>>>,
    sample: Box<dyn Fn(Vec<GpuEvidence>) -> Result<AdmissionEvidence> + Send + Sync>,
    #[cfg(test)]
    snapshot_delay: Duration,
}

struct LogWindow {
    container: String,
    exited: bool,
    offset: u64,
    data: LogChunk,
}

impl DockerWorker {
    pub fn new(root: PathBuf, config: PathBuf) -> Self {
        Self {
            root,
            config,
            docker: std::env::var_os("TRACTI_DOCKER").unwrap_or_else(|| "docker".into()),
            sample: Box::new(evidence::sample),
            #[cfg(test)]
            snapshot_delay: Duration::ZERO,
            devices: evidence::devices,
            log_window: None,
            getent: "/usr/bin/getent".into(),
            resident: Box::new(evidence::resident),
        }
    }

    /// Called by the forced endpoint after re-exec with an empty environment.
    pub fn locked(root: Option<PathBuf>, config: Option<PathBuf>) -> Result<Self> {
        Self::locked_at(cli::account_home("/usr/bin/getent".as_ref())?, root, config)
    }

    fn locked_at(home: PathBuf, root: Option<PathBuf>, config: Option<PathBuf>) -> Result<Self> {
        #[cfg(feature = "test-deadlines")]
        let explicit = root.is_some() && config.is_some();
        let root = root.unwrap_or_else(|| home.join(".local/share/tracti/worker"));
        let config = config.unwrap_or_else(|| home.join(".config/tracti/jobs.toml"));
        ensure!(
            root.is_absolute() && config.is_absolute(),
            "forced paths must be absolute"
        );
        let mut worker = Self::new(root, config);
        worker.docker = "/usr/bin/docker".into();
        // CPU-only. Docker info supplies the runtime registration finding.
        worker.devices = |_| vec![];
        worker.log_window = Some(Default::default());
        // Only test builds can parse a synthetic policy. Missing fixtures
        // must fail closed, never fall back to the system Docker client.
        #[cfg(feature = "test-deadlines")]
        if explicit && Settings::load(&worker.config)?.fixture_docker {
            let fixture = worker.root.join("fixture-docker");
            ensure!(fixture.is_file(), "missing synthetic Docker fixture");
            worker.docker = fixture.into();
        }
        Ok(worker)
    }

    fn lock(&self) -> Result<Session<'_>> {
        let (lock, journal) = Journal::lock(&self.root)?;
        self.session(Some(lock), journal)
    }

    fn session(&self, lock: Option<File>, journal: Journal) -> Result<Session<'_>> {
        let settings = Settings::load(&self.config)?;
        Ok(Session {
            worker: self,
            root: self.root.canonicalize()?,
            retention: settings.retention(),
            policy: settings.worker,
            lock,
            journal,
        })
    }

    pub fn status(&self) -> Result<WorkerStatus> {
        let mut session = self.lock()?;
        session.unlock();
        session.status(&mut Containers::new())
    }

    fn exchange(&self, request: AgentRequest) -> Result<AgentReply> {
        let deadline = Instant::now() + crate::process::budget(&request.command);
        let mut session = if matches!(request.command, AgentCommand::Hello) {
            self.session(None, Journal::snapshot(&self.root)?)?
        } else {
            self.lock()?
        };
        let correct_target = match &request.worker_id {
            Some(id) => id == &session.journal.worker_id,
            None => matches!(request.command, AgentCommand::Hello),
        };
        if request.protocol != JOBS_AGENT_PROTOCOL || !correct_target {
            return Ok(AgentReply::Refused(PendingReason::ProtocolMismatch));
        }
        let controller = request.controller_id;
        if controller.trim().is_empty()
            || controller.contains('\0')
            || session
                .journal
                .controller
                .as_ref()
                .is_some_and(|id| id != &controller)
        {
            return Ok(AgentReply::Refused(PendingReason::ControllerMismatch));
        }
        match request.command {
            AgentCommand::Hello => {
                let status = session.status(&mut Containers::new())?;
                // A concurrent enrollment may have committed during Docker info.
                // Never advertise a different controller's capabilities.
                let current = Journal::snapshot(&self.root)?;
                ensure!(current.worker_id == session.journal.worker_id);
                if current
                    .controller
                    .as_ref()
                    .is_some_and(|id| id != &controller)
                {
                    return Ok(AgentReply::Refused(PendingReason::ControllerMismatch));
                }
                let mut caps = status.capabilities;
                caps.enrolled = Some(current.controller.is_some());
                Ok(AgentReply::Hello(caps))
            }
            AgentCommand::Enroll if !session.policy.enabled => {
                Ok(AgentReply::Refused(PendingReason::Disabled))
            }
            AgentCommand::Enroll => {
                if controller.len() > 1024 {
                    return Ok(AgentReply::Invalid);
                }
                session.journal.controller = Some(controller);
                session.journal.save(&session.root)?;
                Ok(AgentReply::Enrolled)
            }
            _ if session.journal.controller.is_none() => {
                Ok(AgentReply::Refused(PendingReason::ControllerMismatch))
            }
            AgentCommand::Wait {
                attempt,
                timeout_ms,
            } if timeout_ms <= MAX_WAIT_MS => {
                let until = Instant::now() + Duration::from_millis(timeout_ms.into());
                loop {
                    let Some(owned) = session.find(attempt)? else {
                        return Ok(AgentReply::NotFound);
                    };
                    let remaining = until.saturating_duration_since(Instant::now());
                    if remaining.is_zero() || owned.container.exit.is_some() {
                        return Ok(AgentReply::Observed(owned.container));
                    }
                    // A stop or collect must be able to run during Wait.
                    drop(session);
                    std::thread::sleep(remaining.min(Duration::from_millis(100)));
                    session = self.lock()?;
                    ensure!(
                        session.journal.controller.as_ref() == Some(&controller)
                            && Some(&session.journal.worker_id) == request.worker_id.as_ref()
                    );
                }
            }
            command => session.execute(command, deadline),
        }
    }
}

impl Worker for DockerWorker {
    fn call(&self, request: AgentRequest) -> Result<AgentResponse, TransportError> {
        check_frame(&request)?;
        let request_id = request.request_id;
        // Never propagate process diagnostics or mistake a lost Docker
        // result for a definitive pre-launch refusal.
        let reply = self.exchange(request).map_err(|_| TransportError::Lost)?;
        let response = AgentResponse {
            protocol: JOBS_AGENT_PROTOCOL,
            request_id,
            worker_now: crate::worker::reply_clock(&reply, chrono::Utc::now),
            reply,
        };
        check_frame(&response)?;
        Ok(response)
    }
}

struct Session<'a> {
    worker: &'a DockerWorker,
    root: PathBuf,
    policy: WorkerPolicy,
    retention: u32,
    lock: Option<File>,
    journal: Journal,
}

const CONFLICT: AgentReply = AgentReply::Refused(PendingReason::InventoryConflict);

fn operation_lock(path: &Path) -> Result<File> {
    let lock = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    lock.lock()?;
    Ok(lock)
}

type Containers = BTreeMap<AttemptId, cli::Owned>;

enum Scope {
    Job(AttemptId),
    Worker { deadline: Instant },
}

impl Session<'_> {
    fn unlock(&mut self) {
        drop(self.lock.take());
    }

    // A different process may have enrolled, launched or fenced an attempt
    // while this one was in Docker. Never overwrite that process's journal.
    // Return the old session so the caller can check what it sampled.
    fn relock(&mut self) -> Result<Self> {
        debug_assert!(self.lock.is_none());
        let fresh = self.worker.lock()?;
        ensure!(
            fresh.root == self.root
                && fresh.journal.worker_id == self.journal.worker_id
                && fresh.journal.controller == self.journal.controller
        );
        Ok(std::mem::replace(self, fresh))
    }

    // Serialize potentially long mutations of a single job. Never acquire
    // this lock while holding launch.lock. Launch itself checks the durable
    // stop/collection intent and can refuse immediately.
    fn job_lock(&mut self, job: JobId) -> Result<File> {
        use std::os::unix::fs::MetadataExt;
        loop {
            self.unlock();
            let lock = operation_lock(&self.root.join(format!("job-{}.lock", job.0)))?;
            self.relock()?;
            // A waiter may have opened the retired inode before its owner
            // unlinked it. Never operate until we hold the published lock.
            if lock.metadata()?.nlink() != 0 {
                return Ok(lock);
            }
        }
    }

    fn snapshot<T>(
        &mut self,
        scope: Scope,
        probe: impl Fn(&Self, &mut Containers) -> Result<T>,
    ) -> Result<(Containers, T)> {
        self.try_snapshot(scope, probe)?
            .context("worker snapshot changed repeatedly")
    }

    // None means the sample succeeded but was superseded on the last
    // try. The current journal is locked. Probe and I/O errors propagate.
    fn try_snapshot<T>(
        &mut self,
        scope: Scope,
        probe: impl Fn(&Self, &mut Containers) -> Result<T>,
    ) -> Result<Option<(Containers, T)>> {
        let target = match scope {
            Scope::Job(attempt) => Some(attempt),
            Scope::Worker { .. } => None,
        };
        let retry_until = Instant::now() + Duration::from_secs(30);
        let mut tries = 0;
        loop {
            tries += 1;
            self.unlock();
            let mut all = Containers::new();
            // A later row or host probe can invalidate the whole sample.
            // Save verified observations even then, only for known IDs.
            let sample = self
                .cli()
                .inventory(target, &mut all)
                .and_then(|()| probe(self, &mut all));
            let before = self.relock()?;
            let stable = match target {
                Some(attempt) => before.journal.same_job(&self.journal, attempt.job),
                None => before.journal == self.journal && before.policy == self.policy,
            };
            let mut changed = false;
            for owned in all.values_mut() {
                let c = &mut owned.container;
                // Even a superseded sample may have seen the only exit before
                // removal. Merge only the same attempt and immutable full ID.
                if (!stable || sample.is_err())
                    && self.journal.container_ids.get(&c.name) != Some(&owned.id)
                {
                    continue;
                }
                if !self.journal.container_ids.contains_key(&c.name) {
                    self.journal
                        .container_ids
                        .insert(c.name.clone(), owned.id.clone());
                    changed = true;
                }
                changed |= self.journal.observe(owned);
            }
            if changed {
                self.journal.save(&self.root)?;
            }
            if stable {
                return Ok(Some((all, sample?)));
            }
            let now = Instant::now();
            #[cfg(test)]
            let now = now + self.worker.snapshot_delay;
            let retry = match scope {
                Scope::Job(_) => tries < 4,
                // One slow relock can consume the whole retry window.
                // Allow a second sample within the exchange budget.
                Scope::Worker { deadline } => now < deadline && (tries == 1 || now < retry_until),
            };
            if !retry {
                sample?;
                return Ok(None);
            }
        }
    }

    fn find(&mut self, attempt: AttemptId) -> Result<Option<cli::Owned>> {
        Ok(self
            .snapshot(Scope::Job(attempt), |_, _| Ok(()))?
            .0
            .remove(&attempt))
    }

    fn find_for_cleanup(&mut self, attempt: AttemptId) -> Result<Option<cli::Owned>> {
        let name = attempt.container_name();
        let (mut all, ()) = self.snapshot(Scope::Job(attempt), |session, all| {
            if all.is_empty()
                && (session.journal.container_ids.contains_key(&name)
                    || session
                        .journal
                        .attempts
                        .get(&name)
                        .and_then(Record::digest)
                        .is_some())
                && let Some(owned) = session.cli().direct(attempt)?
            {
                all.insert(attempt, owned);
            }
            Ok(())
        })?;
        Ok(all.remove(&attempt))
    }

    fn cli(&self) -> Cli<'_> {
        Cli {
            program: &self.worker.docker,
            getent: &self.worker.getent,
            root: &self.root,
            journal: &self.journal,
            oom_deadline: Default::default(),
        }
    }

    fn status(&self, all: &mut Containers) -> Result<WorkerStatus> {
        let info = self.cli().info()?;
        let registered = info.runtimes.contains_key("nvidia");
        // Registration alone proves nothing about device access.
        let runtime = (!registered).then_some(false);
        let mut pool = self.policy.pool.clone();
        pool.cpus = pool.cpus.min(info.cpus);

        // Finish Docker, volume and GPU probes before pairing the host
        // reading with cgroup readings. No credit if either side is absent.
        let devices = (self.worker.devices)(runtime);
        let resident = |o: &cli::Owned| o.pid.and_then(|pid| (self.worker.resident)(pid, &o.id));
        for owned in all.values_mut() {
            owned.container.resident = resident(owned);
        }
        let evidence = (self.worker.sample)(devices)?;
        for owned in all.values_mut() {
            owned.container.resident = owned
                .container
                .resident
                .zip(resident(owned))
                .map(|(before, after)| before.min(after));
        }
        Ok(WorkerStatus {
            capabilities: Capabilities {
                enrolled: None,
                nvidia_registered: Some(registered),
                worker_id: self.journal.worker_id.clone(),
                enabled: self.policy.enabled,
                docker: info.usable(),
                pool,
                reserve: self.policy.reserve,
                allowed_images: self.policy.allowed_images.clone(),
                volumes: self
                    .policy
                    .volumes
                    .iter()
                    .map(|(name, v)| (name.clone(), v.read_only))
                    .collect(),
                gpu_devices: Default::default(),
            },
            controller_id: self.journal.controller.clone(),
            cpu_count: Some(info.cpus),
            nvidia_runtime_registered: Some(registered),
            nvidia_runtime: runtime,
            evidence,
        })
    }

    fn record(&mut self, attempt: AttemptId, record: Record) -> Result<()> {
        self.journal.replace(attempt, record);
        self.journal.save(&self.root)
    }

    // A fresh docker logs invocation replays the entire retained stream.
    // Amortize that scan over sequential requests in a locked session.
    // Still verify Docker ownership, journal and store on every request.
    fn logs(
        &self,
        owned: &cli::Owned,
        offset: u64,
        limit: u32,
        secrets: &files::Secrets,
    ) -> Result<LogChunk> {
        let Some(slot) = &self.worker.log_window else {
            return self.cli().logs(owned, offset, limit, secrets);
        };
        let mut slot = slot.lock().unwrap();
        if !secrets.is_empty() || owned.container.unconfirmed_status.is_some() {
            *slot = None;
            return self.cli().logs(owned, offset, limit, secrets);
        }
        // A live window can end before the container's last write.
        let exited = owned.container.exit.is_some();
        if !slot.as_ref().is_some_and(|w| {
            w.container == owned.id
                && w.exited == exited
                && offset == w.offset
                && offset < w.data.next_offset
        }) {
            *slot = Some(LogWindow {
                container: owned.id.clone(),
                exited,
                offset,
                data: self.cli().logs(owned, offset, 8 << 20, secrets)?,
            });
        }
        let w = slot.as_mut().unwrap();
        let remaining = (w.data.next_offset - offset) as usize;
        let start = w.data.bytes.len() - remaining;
        let n = remaining.min(limit as usize);
        w.offset += n as u64;
        let chunk = LogChunk {
            total: w.data.total,
            bytes: w.data.bytes[start..start + n].to_vec(),
            next_offset: w.offset,
            eof: n == remaining && w.data.eof,
        };
        if n == remaining {
            *slot = None;
        }
        Ok(chunk)
    }

    fn execute(&mut self, command: AgentCommand, deadline: Instant) -> Result<AgentReply> {
        use AgentCommand::*;
        match command {
            Inspect => {
                // Serial with the second launch check and Docker create.
                // Unknown legacy mounts and collecting records pin all trees.
                let mut keep = BTreeSet::new();
                let known = self.journal.attempts.values().all(|record| match record {
                    Record::Accepted {
                        snapshot: Some(hash),
                        ..
                    } => {
                        keep.insert(hash.as_str());
                        true
                    }
                    Record::Accepted { snapshot: None, .. } | Record::Collecting { .. } => false,
                    _ => true,
                });
                artifacts::expire(
                    &self.root,
                    known.then_some(&keep),
                    self.retention,
                    std::time::SystemTime::now(),
                );
                let (all, status) = self.snapshot(Scope::Worker { deadline }, Self::status)?;
                let mut containers: Vec<_> = self.journal.missing_exits(&all).collect();
                containers.extend(all.into_values().map(|o| o.container));
                let WorkerStatus {
                    capabilities,
                    evidence,
                    ..
                } = status;
                crate::inventory::reply(
                    Inventory {
                        capabilities,
                        evidence,
                        containers,
                    },
                    |key, bytes| crate::inventory::publish(&self.root, key, bytes),
                )
            }
            InventoryPage { snapshot, offset } if valid_digest(&snapshot) => {
                let file = File::open(self.root.join("inventory").join(&snapshot))?;
                crate::inventory::page(snapshot, offset, file)
            }
            Launch(launch) => self.launch(*launch, deadline),
            Stop {
                attempt,
                digest,
                grace_period,
            } if grace_period <= MAX_GRACE_SECONDS => {
                self.stop(attempt, digest, grace_period, false)
            }
            Fence {
                attempt,
                digest,
                grace_period,
            } if grace_period <= MAX_GRACE_SECONDS => {
                self.stop(attempt, digest, grace_period, true)
            }
            Collect { attempt, digest } => self.collect(attempt, digest),
            HasArtifact { sha256 } if valid_digest(&sha256) => {
                let tree = self.root.join("artifacts").join(sha256);
                let present = tree.is_dir();
                if present {
                    File::open(&tree)?.set_modified(std::time::SystemTime::now())?;
                }
                Ok(AgentReply::Artifact { present })
            }
            PutArtifact {
                sha256,
                offset,
                bytes,
                last,
            } if valid_digest(&sha256)
                && bytes.len() <= MAX_CHUNK_BYTES as usize
                && offset.saturating_add(bytes.len() as u64) <= MAX_ARTIFACT_BYTES =>
            {
                self.unlock();
                artifacts::upload(&self.root, &sha256, offset, &bytes, last)
            }
            Logs { limit, .. } | ReadOutput { limit, .. }
                if !(1..=MAX_CHUNK_BYTES).contains(&limit) =>
            {
                Ok(AgentReply::Invalid)
            }
            Logs { attempt, .. } | ReadOutput { attempt, .. } | OutputManifest { attempt } => {
                let Some(owned) = self.find(attempt)? else {
                    return Ok(AgentReply::NotFound);
                };
                if !matches!(
                    self.journal.attempts.get(&attempt.container_name()),
                    Some(Record::Accepted { .. })
                ) {
                    return Ok(AgentReply::NotFound);
                }
                self.unlock();
                let names: BTreeSet<_> = self
                    .journal
                    .writers(attempt.job)
                    .flat_map(|w| w.secrets.iter().cloned())
                    .collect();
                let (secrets, version) =
                    files::secrets(&self.root, &names.into_iter().collect::<Vec<_>>())?;
                if self
                    .journal
                    .writers(attempt.job)
                    .any(|w| !w.secrets.is_empty() && w.store != version)
                {
                    return Ok(AgentReply::Refused(PendingReason::Policy));
                }
                let read = match command {
                    Logs { offset, limit, .. } => self
                        .logs(&owned, offset, limit, &secrets)
                        .map(AgentReply::Logs),
                    ReadOutput {
                        path,
                        offset,
                        limit,
                        ..
                    } => files::read_output(
                        &files::outputs(&self.root, attempt.job)?,
                        path,
                        offset,
                        limit,
                        &secrets,
                    ),
                    _ => files::manifest(
                        &files::outputs(&self.root, attempt.job)?,
                        attempt,
                        &secrets,
                    ),
                };
                let reply = match read {
                    Err(e) if e.is::<files::LiteralSecret>() => AgentReply::SecretWithheld,
                    other => other?,
                };
                // Discard a read if another writer could have joined mid-read.
                let fresh = self.worker.lock()?;
                ensure!(
                    self.root == fresh.root
                        && self.journal.same_read_sources(&fresh.journal, attempt.job)
                );
                Ok(reply)
            }
            _ => Ok(AgentReply::Invalid),
        }
    }

    fn launch(&mut self, launch: Launch, deadline: Instant) -> Result<AgentReply> {
        let attempt = launch.attempt;
        let name = attempt.container_name();
        let resolved = &launch.resolved;
        let spec = &resolved.spec;
        let previous = self.journal.attempts.get(&name);
        if let Some(record) = previous
            && !matches!(
                record,
                Record::Accepted {
                    stopping: false,
                    ..
                }
            )
        {
            return Ok(CONFLICT);
        }
        if previous.is_none() && !self.policy.enabled {
            self.record(attempt, Record::Fenced)?;
            return Ok(AgentReply::Refused(PendingReason::Disabled));
        }
        self.unlock();
        let valid = spec.validate().is_ok()
            && digest(spec, &resolved.artifact).as_ref() == Ok(&resolved.digest)
            && (spec.source.mode == SourceMode::None) == resolved.artifact.is_none()
            && resolved.artifact.as_ref().is_none_or(|a| {
                valid_digest(&a.sha256)
                    && !a.git_commit.trim().is_empty()
                    && (spec.source.mode != SourceMode::Head || !a.dirty)
            });
        if !valid {
            self.relock()?;
            if self.journal.attempts.contains_key(&name) {
                return Ok(CONFLICT);
            }
            self.record(attempt, Record::Fenced)?;
            return Ok(AgentReply::Invalid);
        }
        let Some((mut all, (status, prepared))) =
            self.try_snapshot(Scope::Worker { deadline }, |session, all| {
                let prepared = (session.policy.enabled
                    && !session.journal.attempts.contains_key(&name))
                .then(|| session.cli().prepare(&launch, &session.policy));
                Ok((session.status(all)?, prepared))
            })?
        else {
            // Another launch might have won while we sampled. Acceptance
            // always precedes create and no attempt record is ever deleted.
            if self.journal.attempts.contains_key(&name) {
                return Ok(CONFLICT);
            }
            self.record(attempt, Record::Fenced)?;
            return Ok(AgentReply::Refused(PendingReason::Pressured));
        };
        if let Some(previous) = self.journal.attempts.get(&name) {
            if matches!(
                previous,
                Record::Accepted {
                    stopping: false,
                    ..
                }
            ) && let Some(owned) = all.remove(&attempt)
                && owned.container.digest == resolved.digest
                && owned.container.reservation == launch.reservation
            {
                return Ok(AgentReply::Launched {
                    container: owned.container,
                    evidence: status.evidence,
                });
            }
            return Ok(CONFLICT);
        }
        // No refusal may escape before the fence has reached disk.
        self.record(attempt, Record::Fenced)?;
        if !self.policy.enabled {
            return Ok(AgentReply::Refused(PendingReason::Disabled));
        }
        let prefix = format!("tracti-{}-a", attempt.job.0);
        if self.journal.attempts.iter().any(|(key, r)| {
            key.starts_with(&prefix)
                && (r.digest().is_some_and(|d| d != resolved.digest)
                    || (matches!(r, Record::Accepted { .. }) && !self.journal.exited(key))
                    || matches!(
                        r,
                        Record::Accepted { stopping: true, .. }
                            | Record::Collecting { .. }
                            | Record::CleanupFailed { .. }
                    ))
        }) || all.values().any(|o| {
            o.container.attempt.job == attempt.job
                && (o.container.exit.is_none() || o.container.unconfirmed_status.is_some())
        }) {
            return Ok(CONFLICT);
        }
        if let Some(a) = &resolved.artifact {
            match self
                .root
                .join("artifacts")
                .join(&a.sha256)
                .symlink_metadata()
            {
                Ok(meta) if meta.is_dir() => {}
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
                _ => return Ok(AgentReply::Refused(PendingReason::ArtifactMissing)),
            }
        }
        if let Err(reason) = validate_reservation(
            spec,
            &launch.reservation,
            &status.capabilities,
            &status.evidence,
            &self.held(&all),
        ) {
            return Ok(AgentReply::Refused(reason));
        }
        let create = match prepared.expect("validated launch") {
            Ok(create) => create,
            Err(e) if e.is::<std::io::Error>() => return Err(e),
            Err(_) => return Ok(AgentReply::Refused(PendingReason::Policy)),
        };
        fs::create_dir_all(self.root.join("outputs").join(attempt.job.0.to_string()))?;
        self.record(
            attempt,
            Record::Accepted {
                digest: resolved.digest.clone(),
                reservation: launch.reservation,
                protection: Protection {
                    secrets: spec.secrets.clone(),
                    store: create.store,
                },
                snapshot: Some(
                    resolved
                        .artifact
                        .as_ref()
                        .map(|a| a.sha256.clone())
                        .unwrap_or_default(),
                ),
                stopping: false,
            },
        )?;
        let id = self.cli().create(create, attempt)?;
        self.journal.runs.insert(name.clone(), Run::default());
        self.journal.container_ids.insert(name.clone(), id.clone());
        self.journal.save(&self.root)?;
        self.cli().start(&id)?;
        self.journal
            .runs
            .get_mut(&name)
            .expect("start intent")
            .execution = Execution::Started;
        self.journal.save(&self.root)?;
        let mut owned = self.cli().inspect(&id)?;
        if self.journal.observe(&mut owned) {
            self.journal.save(&self.root)?;
        }
        Ok(AgentReply::Launched {
            container: owned.container,
            evidence: status.evidence,
        })
    }

    fn held<'a>(&'a self, all: &BTreeMap<AttemptId, cli::Owned>) -> Vec<Held<'a>> {
        let by_name: BTreeMap<_, _> = all
            .values()
            .map(|o| (o.container.name.as_str(), &o.container))
            .collect();
        self.journal
            .attempts
            .iter()
            .filter_map(|(name, record)| {
                let observed = by_name.get(name.as_str());
                let reservation = match record {
                    Record::Accepted { reservation, .. } => reservation,
                    Record::Collecting { reservation, .. } => {
                        // Removal can hide a verified exit. Never infer one
                        // from a partial timestamp or a missing ID alone.
                        if self.journal.exited(name)
                            && observed.is_none_or(|c| {
                                c.exit.is_some()
                                    || matches!(
                                        c.unconfirmed_status.as_deref(),
                                        Some("removing" | "dead")
                                    )
                            })
                        {
                            return None;
                        }
                        return Some(Held {
                            reservation,
                            resident: None,
                        });
                    }
                    _ => return None,
                };
                // Missing attempts without a confirmed exit still hold their limit.
                if observed.map_or_else(
                    || self.journal.exited(name),
                    |c| c.exit.is_some() && c.unconfirmed_status.is_none(),
                ) {
                    return None;
                }
                Some(Held {
                    reservation,
                    resident: observed.and_then(|c| c.resident),
                })
            })
            .collect()
    }

    fn stop(
        &mut self,
        attempt: AttemptId,
        digest: String,
        grace: u32,
        fence: bool,
    ) -> Result<AgentReply> {
        let result = self.durable_stop(attempt, digest.clone(), grace, fence);
        if let Err(e) = &result
            && (e
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == ErrorKind::StorageFull)
                || e.downcast_ref::<serde_json::Error>()
                    .and_then(|e| e.io_error_kind())
                    == Some(ErrorKind::StorageFull))
        {
            // Even creating the job lock can fail. Only stop an already
            // accepted writer, using the immutable ID persisted before start.
            // Do not remove it or acknowledge anything until a durable retry.
            self.unlock();
            let name = attempt.container_name();
            if self.relock().is_ok()
                && matches!(self.journal.attempts.get(&name), Some(Record::Accepted {digest: d, ..}) if *d == digest)
                && self.journal.container_ids.contains_key(&name)
            {
                self.unlock();
                if let Ok(Some(owned)) = self.cli().direct(attempt)
                    && owned.needs_stop()
                {
                    let _ = self.cli().stop(&owned, grace);
                }
            }
            return Ok(AgentReply::StorageFull);
        }
        result
    }

    fn durable_stop(
        &mut self,
        attempt: AttemptId,
        digest: String,
        grace: u32,
        fence: bool,
    ) -> Result<AgentReply> {
        let _operation = self.job_lock(attempt.job)?;
        let name = attempt.container_name();
        if !valid_digest(&digest)
            || self
                .journal
                .attempts
                .get(&name)
                .and_then(Record::digest)
                .is_some_and(|d| d != digest)
        {
            return Ok(CONFLICT);
        }
        let collected = matches!(
            self.journal.attempts.get(&name),
            Some(Record::Collected { .. })
        );
        let owned = if collected {
            None
        } else {
            self.find_for_cleanup(attempt)?
        };
        // Launch can win the race while find_for_cleanup is sampling.
        let confirmed_exit = self.journal.exited(&name);
        let record = self.journal.attempts.get_mut(&name);
        if record
            .as_deref()
            .and_then(Record::digest)
            .is_some_and(|d| d != digest)
        {
            return Ok(CONFLICT);
        }
        let removed = if let Some(mut owned) = owned {
            match record {
                Some(Record::Accepted { stopping, .. }) => *stopping = true,
                Some(Record::Collecting { .. }) if owned.collectible(confirmed_exit) => (),
                _ => return Ok(CONFLICT),
            }
            self.journal.save(&self.root)?;
            if owned.needs_stop() {
                self.unlock();
                owned = self.cli().stop(&owned, grace)?;
                self.relock()?;
                if self.journal.observe(&mut owned)
                    && (owned.container.unconfirmed_status.is_some()
                        || owned.container.exit.is_none())
                {
                    self.journal.save(&self.root)?;
                }
            }
            // Never try to force-remove a possible live writer. An unconfirmed
            // state cannot stand in for an exit, even with cached evidence.
            let remove = owned.container.unconfirmed_status.is_some()
                || (owned.container.started_at.is_none() && owned.container.exit.is_none());
            if remove {
                self.unlock();
                self.cli().remove(&owned)?;
                self.relock()?;
            } else {
                ensure!(owned.container.exit.is_some(), "stop not confirmed");
                if let Some(Record::Accepted { stopping, .. }) =
                    self.journal.attempts.get_mut(&name)
                {
                    *stopping = false;
                }
            }
            remove
        } else {
            // Missing accepted attempts have passed both independent probes.
            // A create without start intent may still publish a harmless ID.
            if matches!(record, Some(Record::Accepted { .. }))
                && !self.journal.container_ids.contains_key(&name)
            {
                self.journal.late_creates.insert(name.clone());
            }
            true
        };
        if removed {
            self.recover_history(&name)?;
            match self.journal.attempts.get(&name) {
                Some(Record::Collected { .. } | Record::CleanupFailed { .. }) => (),
                Some(Record::Collecting { .. }) => self.journal.replace(
                    attempt,
                    Record::CleanupFailed {
                        digest: digest.clone(),
                        errno: None,
                    },
                ),
                _ => self.journal.replace(
                    attempt,
                    Record::Removed {
                        digest: digest.clone(),
                    },
                ),
            }
        }
        self.journal.save(&self.root)?;
        if collected {
            self.retire_lock(attempt.job);
        }
        let Run {
            execution,
            started_at,
            exit,
            oom_evidence,
            ..
        } = self.journal.runs.get(&name).cloned().unwrap_or(Run {
            execution: Execution::NeverStarted,
            ..Run::default()
        });
        Ok(if fence {
            AgentReply::Fenced {
                attempt,
                digest,
                execution,
                started_at,
                exit,
                oom_evidence,
            }
        } else {
            AgentReply::Stopped {
                attempt,
                execution,
                started_at,
                exit,
                oom_evidence,
            }
        })
    }

    // The job lock spans the optional event query. Never use the result as
    // evidence of removal. A later replay may fill a missing endpoint.
    fn recover_history(&mut self, name: &str) -> Result<()> {
        if let Some(run) = self.journal.runs.get(name)
            && run.execution != Execution::NeverStarted
            && (run.started_at.is_none()
                || run.exit.is_none()
                || run.oom_evidence == OomEvidence::Unknown)
        {
            self.unlock();
            let id = self
                .journal
                .container_ids
                .get(name)
                .ok_or_else(|| anyhow::anyhow!("missing container ID"))?;
            let history = self.cli().removed_run(id);
            self.relock()?;
            if let Ok(history) = history {
                self.journal
                    .runs
                    .get_mut(name)
                    .expect("start intent")
                    .merge(history);
            }
        }
        Ok(())
    }

    fn collect(&mut self, attempt: AttemptId, digest: String) -> Result<AgentReply> {
        let _operation = self.job_lock(attempt.job)?;
        let name = attempt.container_name();
        if !valid_digest(&digest) {
            return Ok(AgentReply::Invalid);
        }
        let Some(record) = self.journal.attempts.get(&name) else {
            return Ok(AgentReply::NotFound);
        };
        if record.digest().is_some_and(|d| d != digest) {
            return Ok(AgentReply::Invalid);
        }
        if matches!(record, Record::Collected { .. }) {
            self.retire_lock(attempt.job);
            return Ok(AgentReply::Collected);
        }
        let owned = self.find_for_cleanup(attempt)?;
        let confirmed_exit = self.journal.exited(&name);
        match self.journal.attempts.get(&name) {
            Some(Record::Accepted {
                digest: expected,
                reservation,
                ..
            }) if owned.is_none() && *expected == digest && confirmed_exit => {
                self.record(
                    attempt,
                    Record::Collecting {
                        digest: digest.clone(),
                        reservation: reservation.clone(),
                    },
                )?;
            }
            Some(Record::Fenced | Record::Removed { .. }) if owned.is_none() => {
                // A never-started container may already be gone. Persist
                // the same retryable output-only intent used after removal.
                self.record(
                    attempt,
                    Record::CleanupFailed {
                        digest: digest.clone(),
                        errno: None,
                    },
                )?;
            }
            Some(
                Record::Collecting {
                    digest: expected, ..
                }
                | Record::CleanupFailed {
                    digest: expected, ..
                },
            ) => {
                if *expected != digest {
                    return Ok(AgentReply::Invalid);
                }
            }
            _ => {
                let Some(item) = &owned else {
                    return Ok(AgentReply::NotFound);
                };
                if item.container.digest != digest || !item.collectible(confirmed_exit) {
                    return Ok(AgentReply::Invalid);
                }
                self.record(
                    attempt,
                    Record::Collecting {
                        digest: digest.clone(),
                        reservation: item.container.reservation.clone(),
                    },
                )?;
            }
        }
        let prefix = format!("tracti-{}-a", attempt.job.0);
        let last = !self.journal.attempts.iter().any(|(k, v)| {
            k != &name
                && k.starts_with(&prefix)
                && matches!(v, Record::Accepted { .. } | Record::Collecting { .. })
        });
        self.unlock();
        if let Some(item) = owned {
            ensure!(item.collectible(confirmed_exit));
            self.cli().remove(&item)?;
        }
        let cleanup = if last {
            fs::create_dir_all(self.root.join("outputs"))
                .and_then(|()| files::clean(&self.root, attempt.job))
        } else {
            Ok(())
        };
        self.relock()?;
        self.recover_history(&name)?;
        ensure!(matches!(self.journal.attempts.get(&name),
            Some(Record::Collecting { digest: expected, .. } | Record::CleanupFailed { digest: expected, .. })
                if *expected == digest));
        if let Err(e) = cleanup {
            let errno = e.raw_os_error();
            self.record(attempt, Record::CleanupFailed { digest, errno })?;
            return Ok(AgentReply::OutputCleanupFailed { attempt, errno });
        }
        self.record(attempt, Record::Collected { digest })?;
        self.retire_lock(attempt.job);
        Ok(AgentReply::Collected)
    }

    // Called with both locks held. A waiter rechecks the link count after
    // acquiring both. Only durable fences and retirement markers may remain.
    fn retire_lock(&self, job: JobId) {
        let prefix = format!("tracti-{}-a", job.0);
        if self.journal.attempts.iter().all(|(k, r)| {
            !k.starts_with(&prefix)
                || matches!(
                    r,
                    Record::Collected { .. } | Record::Fenced | Record::Removed { .. }
                )
        }) {
            let _ = fs::remove_file(self.root.join(format!("job-{}.lock", job.0)));
        }
    }
}

#[cfg(test)]
mod tests;
