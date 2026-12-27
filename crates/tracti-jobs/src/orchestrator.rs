mod artifacts;
mod outputs;
mod routes;
use crate::{
    Clock, Worker,
    admission::{valid_capabilities, valid_evidence},
    job_transition, resolve,
    schedule::{self, Fleet, Sample, matches},
    state::terminal,
    store::{Db, Observation, Receipt, Record, Store},
    worker::{TransportError, check_frame},
};
use routes::{Action, Pending};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    path::Path,
    sync::{
        Arc, Mutex, TryLockError,
        atomic::{AtomicU64, Ordering},
    },
};
use tracti_model::{ApiError, api::ApiResult, jobs::*};

/// A single scheduler calls tick. JobsApi calls may race with it. All worker
/// waits happen outside transactions. A nonblocking pipe write checks
/// the current enrollment under the same writer lock as node removal.
pub struct Orchestrator(Arc<Queue>);

impl std::ops::Deref for Orchestrator {
    type Target = Queue;
    fn deref(&self) -> &Queue {
        &self.0
    }
}

// Background work owns the scheduler file description until its last
// exchange and commit. Only this crate creates background references.
#[doc(hidden)]
pub struct Queue {
    pub(crate) store: Store,
    settings: OrchestratorSettings,
    workers: BTreeMap<String, Arc<dyn Worker>>,
    #[cfg(target_os = "linux")]
    remote: routes::Remote,
    clock: Clock,
    next_request: AtomicU64,
    tick_guard: Mutex<bool>,
    // Order matching replies from concurrent exchanges through their
    // evidence writes. Never hold this across a worker call.
    receipts: Mutex<()>,
    serving: bool,
    waiting: Mutex<BTreeMap<String, usize>>,
    scheduler: File,
    #[cfg(target_os = "linux")]
    pub(crate) shutdown: Arc<crate::JobShutdown>,
    pub(crate) directory: std::path::PathBuf,
    pub(crate) retention_secs: Option<u32>,
    pub(crate) local: Option<std::path::PathBuf>,
}

// Release every unsent reservation on early returns and unwind. If the
// database itself is unavailable the durable rows are retried before the
// next owner's first inspection. A delivery already begun has no such row.
type Delivery = (
    JobNode,
    AttemptId,
    Arc<dyn Worker>,
    AgentRequest,
    Arc<BTreeSet<AttemptId>>,
);
struct Batch<'a> {
    queue: &'a Orchestrator,
    known_unsent: Mutex<BTreeSet<AttemptId>>,
    scope: BTreeSet<AttemptId>,
    complete: bool,
}
impl Batch<'_> {
    fn finish(&mut self) -> ApiResult<()> {
        let pending = self
            .known_unsent
            .get_mut()
            .unwrap_or_else(|e| e.into_inner());
        while let Some(&id) = pending.first() {
            // Saving the requeue itself failed after a local pre-write
            // error. Restore the proof separately so even a repeated
            // failure updating jobs cannot erase it.
            self.queue.store.tx(|db| db.reserve_delivery(id))?;
            pending.remove(&id);
        }
        self.queue.release_unsent(|id| self.scope.contains(&id))?;
        self.complete = true;
        Ok(())
    }
}
impl Drop for Batch<'_> {
    fn drop(&mut self) {
        if !self.complete && self.finish().is_err() {
            eprintln!("tracti jobs: unsent reservation cleanup pending");
        }
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        // A forked child may still share the open file description. Release
        // ownership explicitly, including after a panic during tick.
        if *self.tick_guard.get_mut().unwrap_or_else(|e| e.into_inner()) {
            let _ = self.scheduler.unlock();
        }
    }
}

impl Orchestrator {
    pub fn open(
        directory: &Path,
        settings: OrchestratorSettings,
        workers: BTreeMap<String, Arc<dyn Worker>>,
        clock: Clock,
    ) -> ApiResult<Self> {
        if settings.bypass_limit == 0 {
            return Err(ApiError::invalid("bypass_limit must be positive"));
        }
        if settings.controller_id.trim().is_empty() {
            return Err(ApiError::invalid("controller_id required"));
        }
        if settings.controller_id.len() > 1024 {
            return Err(ApiError::invalid("controller_id exceeds 1024 bytes"));
        }
        let store =
            Store::open(directory, &settings.controller_id).map_err(crate::store::queue_error)?;
        // Keep an independent descriptor for the lifetime of the handle.
        // Never take a file lock on SQLite's own database or WAL files.
        let scheduler = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(
                directory
                    .join("jobs.db")
                    .canonicalize()
                    .map_err(ApiError::internal)?
                    .with_extension("db.scheduler"),
            )
            .map_err(ApiError::internal)?;
        let generation = store.tx(|db| db.next_generation())?;
        Ok(Self(Arc::new(Queue {
            store,
            settings,
            workers,
            #[cfg(target_os = "linux")]
            remote: Default::default(),
            clock,
            tick_guard: Mutex::new(false),
            receipts: Mutex::default(),
            serving: false,
            waiting: Mutex::default(),
            scheduler,
            #[cfg(target_os = "linux")]
            shutdown: Arc::default(),
            directory: directory.canonicalize().map_err(ApiError::internal)?,
            retention_secs: None,
            local: None,
            next_request: AtomicU64::new(u64::from(generation) << 32),
        })))
    }

    /// HTTP handles leave durable worker actions for the scheduler.
    /// CLI handles can still perform them without a scheduler.
    pub fn serving(mut self) -> Self {
        let q = Arc::get_mut(&mut self.0).unwrap();
        q.serving = true;
        q.store.1 = true;
        self
    }

    /// Enable collection after the terminal observation has been retained
    /// for at least this many seconds. The queue alone never expires jobs.
    pub fn with_retention(mut self, seconds: u32) -> Self {
        Arc::get_mut(&mut self.0).unwrap().retention_secs = Some(seconds);
        self
    }

    fn changed<T>(&self, result: ApiResult<T>) -> ApiResult<T> {
        #[cfg(target_os = "linux")]
        if result.is_ok() {
            crate::host::wake(&self.directory);
        }
        result
    }

    fn resolve_request(&self, request: &SubmitJob) -> ApiResult<ResolvedJob> {
        #[cfg(target_os = "linux")]
        if self.local.is_some() {
            crate::host::validate_local(&request.spec)?;
            check_frame(request)
                .map_err(|_| ApiError::invalid("submission exceeds frame limit"))?;
        }
        resolve(request)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn set_local(
        &mut self,
        path: std::path::PathBuf,
        shutdown: Arc<crate::JobShutdown>,
    ) {
        let q = Arc::get_mut(&mut self.0).unwrap();
        q.local = Some(path);
        q.shutdown = shutdown;
        q.store.1 = true;
    }
    fn stopping(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.shutdown.is_stopped()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    fn enrolled(&self, name: &str, id: &str) -> ApiResult<JobNode> {
        self.store.read(|db| {
            db.nodes()?
                .into_iter()
                .find(|n| n.name == name && n.worker_id == id)
                .ok_or_else(|| ApiError::unavailable("worker enrollment changed").into())
        })
    }

    fn call(&self, node: &JobNode, command: AgentCommand) -> Result<AgentReply, PendingReason> {
        self.timed_call(node, command).map(|(reply, _, _)| reply)
    }

    fn timed_call(
        &self,
        node: &JobNode,
        command: AgentCommand,
    ) -> Result<(AgentReply, Receipt, std::sync::MutexGuard<'_, ()>), PendingReason> {
        if self.stopping() {
            return Err(PendingReason::AwaitingTick);
        }
        let worker = self.route(node).ok_or(PendingReason::Unreachable)?;
        let request = self.prepare(Some(&node.worker_id), command)?;
        let id = request.request_id;
        let raw = worker.call(request);
        let receipt = Receipt {
            received: (self.clock)(),
            worker_now: raw.as_ref().ok().and_then(|r| r.worker_now),
        };
        let order = self.receipts.lock().unwrap();
        let response = Self::response(id, raw);
        if !self.current(node) {
            return Err(PendingReason::Unreachable);
        }
        response.map(|reply| (reply, receipt, order))
    }
    fn current(&self, node: &JobNode) -> bool {
        self.store.read(|db| db.current(node)).unwrap_or(false)
    }

    fn prepare(
        &self,
        worker_id: Option<&str>,
        command: AgentCommand,
    ) -> Result<AgentRequest, PendingReason> {
        let request = AgentRequest {
            protocol: JOBS_AGENT_PROTOCOL,
            request_id: self.next_request.fetch_add(1, Ordering::Relaxed),
            controller_id: self.settings.controller_id.clone(),
            worker_id: worker_id.map(str::to_owned),
            command,
        };
        check_frame(&request).map_err(|_| PendingReason::ProtocolMismatch)?;
        Ok(request)
    }

    fn response(
        request_id: u64,
        response: Result<AgentResponse, TransportError>,
    ) -> Result<AgentReply, PendingReason> {
        let response = response.map_err(|e| match e {
            TransportError::InvalidFrame => PendingReason::ProtocolMismatch,
            TransportError::Lost | TransportError::NotSent | TransportError::Unreachable => {
                PendingReason::Unreachable
            }
        })?;
        if response.protocol != JOBS_AGENT_PROTOCOL
            || response.request_id != request_id
            || check_frame(&response).is_err()
        {
            return Err(PendingReason::ProtocolMismatch);
        }
        let valid_ids = match &response.reply {
            AgentReply::Hello(caps) => valid_capabilities(caps),
            AgentReply::Inventory(inv) => {
                valid_capabilities(&inv.capabilities) && valid_evidence(&inv.evidence)
            }
            AgentReply::Launched { evidence, .. } => valid_evidence(evidence),
            _ => true,
        };
        if !valid_ids {
            return Err(PendingReason::ProtocolMismatch);
        }
        match response.reply {
            AgentReply::Refused(reason) => Err(reason),
            AgentReply::Invalid => Err(PendingReason::ProtocolMismatch),
            reply => Ok(reply),
        }
    }

    fn inspect_reply(
        &self,
        node: &JobNode,
        limit: u64,
    ) -> Result<(AgentReply, Receipt, std::sync::MutexGuard<'_, ()>), PendingReason> {
        use PendingReason::ProtocolMismatch;
        let first = self.timed_call(node, AgentCommand::Inspect)?;
        let AgentReply::InventoryPage {
            snapshot,
            offset: 0,
            total,
            mut bytes,
        } = first.0
        else {
            return Ok(first);
        };
        // Release receipt ordering between requests. Only the final page
        // can complete an observation. Keep the original event boundary.
        drop(first.2);
        if !crate::input::valid_digest(&snapshot)
            || bytes.len() != INVENTORY_PAGE_BYTES
            || total <= bytes.len() as u64
            || total > limit
        {
            return Err(ProtocolMismatch);
        }
        loop {
            let offset = bytes.len() as u64;
            let (page, receipt, order) = self.timed_call(
                node,
                AgentCommand::InventoryPage {
                    snapshot: snapshot.clone(),
                    offset,
                },
            )?;
            let AgentReply::InventoryPage {
                snapshot: key,
                offset: at,
                total: size,
                bytes: piece,
            } = page
            else {
                return Err(ProtocolMismatch);
            };
            if key != snapshot
                || at != offset
                || size != total
                || piece.len() as u64 != (total - offset).min(INVENTORY_PAGE_BYTES as u64)
            {
                return Err(ProtocolMismatch);
            }
            bytes.extend(piece);
            if bytes.len() as u64 == total {
                if crate::input::sha256(&bytes) != snapshot {
                    return Err(ProtocolMismatch);
                }
                let inv: Inventory =
                    serde_json::from_slice(&bytes).map_err(|_| ProtocolMismatch)?;
                if !valid_capabilities(&inv.capabilities) || !valid_evidence(&inv.evidence) {
                    return Err(ProtocolMismatch);
                }
                return Ok((AgentReply::Inventory(inv), receipt, order));
            }
        }
    }

    fn inspect_node(&self, node: &JobNode, scheduling: bool) -> ApiResult<Sample> {
        // Another node may have been slow. Only acknowledgements after
        // this node's own boundary can explain a stale running observation.
        let boundary = self
            .store
            .read(|db| db.inventory_boundary(&node.worker_id))?;
        let result = self.inspect_reply(node, boundary.limit);
        let (inventory, timing) = match result {
            Ok((AgentReply::Inventory(i), receipt, order))
                if i.capabilities.worker_id == node.worker_id =>
            {
                (Ok(i), Some((receipt, order)))
            }
            Ok(_) => (Err(PendingReason::ProtocolMismatch), None),
            Err(reason) => (Err(reason), None),
        };
        let received = timing.as_ref().map(|(receipt, _)| receipt.received);
        // A fleet sample can be delayed, superseded by a post-fence
        // refresh, or discarded after a sampled job is removed. Record each
        // scheduler receipt before any of those operations. Plan is read-only.
        if scheduling
            && let (Ok(inv), Some((receipt, _order))) = (&inventory, timing)
            && !inv.containers.is_empty()
        {
            self.store.tx(|db| {
                if !db.current(node)? {
                    return Ok(());
                }
                let mut seen = BTreeSet::new();
                let duplicates: BTreeSet<_> = inv
                    .containers
                    .iter()
                    .filter_map(|c| (!seen.insert(c.attempt)).then_some(c.attempt))
                    .collect();
                for c in &inv.containers {
                    if !confirmed(c) || duplicates.contains(&c.attempt) {
                        continue;
                    }
                    if let Some(mut record) = db.batch_record(c.attempt.job)?
                        && let Some(a) = record.attempts.last()
                        && a.worker_id == node.worker_id
                        && matches(a, c)
                        && a.refusal.is_none()
                        && a.state != AttemptState::NotSent
                    {
                        db.record_timing(&mut record, container_timing(c, receipt))?;
                    }
                }
                Ok(())
            })?;
        }
        let unconfirmed = inventory
            .iter()
            .flat_map(|i| &i.containers)
            .filter(|c| c.unconfirmed_status.is_some())
            .map(|c| c.attempt)
            .collect();
        Ok(Sample {
            unconfirmed: Arc::new(unconfirmed),
            received,
            generation: node.generation,
            // Confirmation can commit before the reply arrives, even if
            // the inventory contains no trace of the lost attempt.
            blocked: (scheduling && inventory.is_ok() && !boundary.pending_fences.is_empty())
                .then_some(PendingReason::InventoryConflict),
            boundary,
            inventory,
            artifacts: BTreeMap::new(),
        })
    }

    // Explicit plan and probe requests also have one fleet-wide HTTP
    // budget. Run their exchanges concurrently, preserving node order.
    fn for_nodes<T: Send>(
        &self,
        nodes: Vec<JobNode>,
        f: impl Fn(JobNode) -> ApiResult<T> + Sync,
    ) -> ApiResult<Vec<T>> {
        if self.local.is_none() || nodes.len() < 2 {
            return nodes.into_iter().map(f).collect();
        }
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            let f = &f;
            for node in nodes {
                handles.push(
                    std::thread::Builder::new()
                        .name("jobs-query".into())
                        .spawn_scoped(scope, move || f(node))
                        .map_err(ApiError::internal)?,
                );
            }
            handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .map_err(|_| ApiError::internal("worker query interrupted"))?
                })
                .collect()
        })
    }

    // Scheduling always inspects the entire fleet. A plan can only
    // place on its specified nodes, so do not contact any others.
    fn inspect(&self, plan: Option<&[String]>) -> ApiResult<Fleet> {
        let mut nodes = self.store.read(|db| db.nodes())?;
        if let Some(names) = plan
            && !names.is_empty()
        {
            nodes.retain(|node| names.contains(&node.name));
        }
        Ok(self
            .for_nodes(nodes, |node| {
                let sample = match self.worker_slot(&node.ssh) {
                    Ok(_slot) => self.inspect_node(&node, plan.is_none())?,
                    Err(_) if plan.is_some() => Sample {
                        unconfirmed: Default::default(),
                        received: None,
                        generation: node.generation,
                        boundary: Default::default(),
                        inventory: Err(PendingReason::Unreachable),
                        blocked: None,
                        artifacts: BTreeMap::new(),
                    },
                    Err(err) => return Err(err),
                };
                Ok((node.name, sample))
            })?
            .into_iter()
            .collect())
    }

    pub(crate) fn acquire(&self) -> ApiResult<std::sync::MutexGuard<'_, bool>> {
        // Only tick takes this guard. API operations can make progress while
        // the scheduler waits for a worker.
        let mut owns_schedule = self.tick_guard.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => ApiError::unavailable("scheduler busy"),
            TryLockError::Poisoned(_) => {
                ApiError::internal("scheduler interrupted, reopen the handle")
            }
        })?;
        if !*owns_schedule {
            self.scheduler.try_lock().map_err(|error| match error {
                std::fs::TryLockError::WouldBlock => {
                    ApiError::unavailable("another scheduler owns this jobs.db")
                }
                std::fs::TryLockError::Error(error) => ApiError::internal(error),
            })?;
            *owns_schedule = true;
        }
        Ok(owns_schedule)
    }

    fn release_unsent(&self, release: impl Fn(AttemptId) -> bool) -> ApiResult<()> {
        self.store.tx(|db| {
            for id in db.unsent()? {
                if !release(id) {
                    continue;
                }
                db.take_delivery(id)?;
                db.finish_unsent(id, (self.clock)(), PendingReason::AwaitingTick)?;
            }
            Ok(())
        })
    }

    /// Retry durable stop intents, reconcile a complete inventory, reserve in
    /// scheduling order, then send each new attempt *once*. No implicit retry.
    pub fn tick(&self) -> ApiResult<()> {
        let _guard = self.acquire()?;
        let (parallel, active) = self.active_deliveries()?;
        self.release_unsent(|id| !active.contains(&id))?;
        if !parallel {
            self.retry_stops(None, None)?;
        }
        self.expire(None, parallel, None)?;
        if !self.stopping() && self.expire_archives().is_err() {
            eprintln!("tracti jobs: snapshot cleanup pending");
        }
        if self.stopping() {
            return Ok(());
        }
        let mut fleet = if parallel {
            self.tick_inventory()?
        } else {
            self.inspect(None)?
        };
        if !parallel {
            self.recover_forced(&mut fleet, None)?;
        }
        if self.stopping() {
            return Ok(());
        }
        let now = (self.clock)();
        self.store.tx(|db| {
            let mut nodes = db.nodes()?;
            retain_current(&mut fleet, &nodes);
            let mut records = db.records()?;
            // A removed attempt can look like an orphan in an older
            // inventory. Retry only the sample that still contains it.
            fleet.retain(|_, sample| {
                !sample.inventory.as_ref().is_ok_and(|inv| {
                    inv.containers.iter().any(|c| {
                        sample.boundary.attempts.contains(&c.attempt)
                            && records
                                .binary_search_by_key(&c.attempt.job, |r| r.job.id)
                                .is_err()
                    })
                })
            });
            for node in &mut nodes {
                let Some(sample) = fleet.get_mut(&node.name) else {
                    continue;
                };
                // An outstanding background fence bars placement from
                // this sample. Still validate and reconcile its other rows.
                let placement_block = sample.blocked.take();
                let mut unreserved = false;
                if let Ok(inv) = &sample.inventory {
                    node.last_contact = sample.received;
                    let caps = &inv.capabilities;
                    // A matching v1 inventory requires a successful enrollment.
                    // Store only inventory facts, never SSH diagnostics.
                    node.probe = Some(NodeProbe {
                        observed_at: sample.received,
                        reachable: true,
                        enabled: Some(caps.enabled),
                        enrolled: Some(true),
                        docker: Some(caps.docker),
                        protocol: Some(JOBS_AGENT_PROTOCOL),
                        nvidia_runtime_registered: caps.nvidia_registered,
                        ..Default::default()
                    });
                    let devices: BTreeMap<_, _> = inv
                        .evidence
                        .devices
                        .iter()
                        .map(|g| (&g.uuid, g.name.clone()))
                        .collect();
                    let ids: BTreeSet<_> = caps
                        .gpu_devices
                        .iter()
                        .chain(devices.keys().copied())
                        .collect();
                    node.capacity = Some(NodeCapacity {
                        cpus: caps.pool.cpus,
                        memory: caps.pool.memory,
                        gpus: ids
                            .into_iter()
                            .map(|uuid| NodeGpu {
                                uuid: uuid.clone(),
                                name: devices.get(uuid).cloned().flatten(),
                                in_pool: caps.gpu_devices.contains(uuid),
                            })
                            .collect(),
                    });
                    let stopped = db.stopped_since(sample.boundary.sequence)?;
                    match schedule::check_inventory(inv, &records, &stopped) {
                        Ok(found) => unreserved = found,
                        Err(reason) => sample.blocked = Some(reason),
                    }
                }
                for record in records
                    .iter_mut()
                    .filter(|r| r.active().is_some_and(|a| a.node == node.name))
                {
                    if record.job.state == JobState::CancelRequested
                        || db.resolving(record.job.id)?.is_some()
                    {
                        continue;
                    }
                    let observation = sample.usable().and_then(|inv| {
                        inv.containers
                            .iter()
                            .find(|c| matches(record.active().unwrap(), c))
                            .ok_or(PendingReason::InventoryConflict)
                    });
                    observe(&db, record, observation, None, now)?;
                }
                // Reconcile other jobs first. A retained unconfirmed row or
                // a live container with a pending fence after forced loss
                // can consume resources without a reservation.
                if unreserved {
                    sample.blocked = Some(PendingReason::InventoryConflict);
                }
                node.blocked = match sample.usable() {
                    Err(reason) => Some(reason),
                    Ok(i) if i.evidence.pressured => Some(PendingReason::Pressured),
                    _ => None,
                };
                db.put_node(node)?;
                sample.blocked = sample.blocked.or(placement_block);
                // Derive uncertainty from reservations so a successful stop or
                // manual resolution clears this block in the same transaction.
                if schedule::blocked_by_attempt(&node.worker_id, &records, &sample.unconfirmed)
                    && sample.usable().is_ok()
                {
                    sample.blocked = Some(PendingReason::InventoryConflict);
                }
            }
            Ok(())
        })?;
        if self.stopping() {
            return Ok(());
        }
        if !parallel {
            self.stage_queued(&mut fleet, None)?;
        }
        if self.stopping() {
            return Ok(());
        }
        let now = (self.clock)();
        let launches = self.store.tx(|db| {
            // Re-read capacity, queue order, draining and identities after I/O.
            let nodes = db.nodes()?;
            retain_current(&mut fleet, &nodes);
            let mut records = db.records()?;
            for node in &nodes {
                if let Some(sample) = fleet.get_mut(&node.name)
                    && sample.usable().is_ok()
                    && schedule::blocked_by_attempt(&node.worker_id, &records, &sample.unconfirmed)
                {
                    sample.blocked = Some(PendingReason::InventoryConflict);
                }
            }
            let before = records.clone();
            let mut cursors = db.cursors()?;
            let launches = schedule::schedule(
                &mut records,
                &nodes,
                &fleet,
                &mut cursors,
                &self.settings,
                now,
            )?;
            // Preflight the exact envelope, including controller, request id
            // and worker-supplied device names, before committing dispatch.
            let mut prepared = Vec::new();
            for (node, launch) in launches {
                let attempt = launch.attempt;
                let request = self.prepare(
                    Some(&node.worker_id),
                    AgentCommand::Launch(Box::new(launch)),
                );
                let worker = self.route(node).ok_or(PendingReason::Unreachable);
                match request.and_then(|req| worker.map(|w| (req, w))) {
                    Ok((request, worker)) => {
                        db.reserve_delivery(attempt)?;
                        prepared.push((
                            node.clone(),
                            attempt,
                            worker,
                            request,
                            fleet[&node.name].unconfirmed.clone(),
                        ))
                    }
                    Err(reason) => {
                        let record = records
                            .iter_mut()
                            .find(|r| r.job.id == attempt.job)
                            .unwrap();
                        record.not_sent(reason)?;
                    }
                }
            }
            db.set_cursors(&cursors)?;
            for (old, new) in before.iter().zip(&records) {
                if new != old {
                    db.save(new, now, new.job.pending)?;
                }
            }
            Ok(prepared)
        })?;
        if launches.is_empty() {
            return Ok(());
        }
        if parallel {
            #[cfg(target_os = "linux")]
            return self.dispatch_background(launches);
        }
        self.deliver_batch(launches)
    }

    fn retry_stops(
        &self,
        node: Option<&JobNode>,
        mut pending: Option<&mut Pending>,
    ) -> ApiResult<()> {
        let tasks = self.store.read(|db| {
            let nodes = db.nodes()?;
            let mut tasks = Vec::new();
            for record in db.records()? {
                let Some(a) = record.active() else { continue };
                let resolve = db.resolving(a.id.job)? == Some(a.id);
                if !resolve && record.job.state != JobState::CancelRequested {
                    continue;
                }
                let Some(route) = nodes
                    .iter()
                    .find(|n| n.worker_id == a.worker_id && n.name == a.node)
                else {
                    continue;
                };
                if node.is_some_and(|n| n.generation != route.generation) {
                    continue;
                }
                tasks.push((record, node.unwrap_or(route).clone(), resolve));
            }
            Ok(tasks)
        })?;
        for (record, route, resolve) in tasks {
            if self.stopping() {
                break;
            }
            let id = record.active().unwrap().id;
            let key = if resolve {
                Action::Fence(id)
            } else {
                Action::Stop(id)
            };
            let retry = move |q: &Self, node: &JobNode| {
                if resolve {
                    let attempt = record.active().unwrap();
                    // A missing acknowledgement leaves the same intent durable.
                    if let Ok((observation, _order)) =
                        q.fence(node, attempt, record.job.resolved.spec.grace_period)
                    {
                        q.finish_resolution(id, node, None, Some(observation))?;
                    }
                } else {
                    q.stop(record, node)?;
                }
                Ok(())
            };
            if let Some(tasks) = &mut pending {
                tasks.add(key, retry);
            } else {
                retry(self, &route)?;
            }
        }
        Ok(())
    }

    fn deliver_batch(&self, launches: Vec<Delivery>) -> ApiResult<()> {
        let mut batch = Batch {
            queue: self,
            known_unsent: Mutex::default(),
            scope: launches.iter().map(|d| d.1).collect(),
            complete: false,
        };
        self.deliver(launches, &batch)?;
        batch.finish()
    }

    fn deliver(&self, launches: Vec<Delivery>, batch: &Batch<'_>) -> ApiResult<()> {
        let mut blocked = BTreeSet::new();
        let mut missing = BTreeSet::new();
        for (node, attempt, worker, request, unconfirmed) in launches {
            if self.stopping() {
                break;
            }
            let id = attempt.job;
            let AgentCommand::Launch(launch) = &request.command else {
                unreachable!()
            };
            let snapshot = launch
                .resolved
                .artifact
                .as_ref()
                .map(|a| (node.generation, a.sha256.clone()));
            // Block the remainder of a node's batch even if the owner
            // resolves uncertainty before this loop reaches the next send.
            let send = self.store.tx(|db| {
                let Some(mut record) = db.batch_record(id)? else {
                    return Ok(false);
                };
                if !dispatching(&record, attempt) {
                    return Ok(false);
                }
                // Cancellation may already have consumed the marker and
                // retired this dispatch. Never send without claiming it.
                anyhow::ensure!(db.take_delivery(attempt)?, "missing delivery reservation");
                let reason = if blocked.contains(&node.worker_id)
                    || schedule::blocked_by_attempt(&node.worker_id, &db.records()?, &unconfirmed)
                {
                    blocked.insert(node.worker_id.clone());
                    PendingReason::InventoryConflict
                } else if snapshot.as_ref().is_some_and(|key| missing.contains(key)) {
                    PendingReason::ArtifactMissing
                } else {
                    return Ok(true);
                };
                record.not_sent(reason)?;
                db.save(&record, (self.clock)(), record.job.pending)?;
                Ok(false)
            })?;
            if !send {
                continue;
            }
            // Leaving a committed delivery intent is the crash boundary.
            // Only a proven local failure before the first byte can undo it.
            let request_id = request.request_id;
            let raw = worker.call(request);
            let at = (self.clock)();
            let _order = self.receipts.lock().unwrap();
            let receipt = raw.as_ref().ok().map(|r| Receipt {
                received: at,
                worker_now: r.worker_now,
            });
            if matches!(
                raw,
                Err(TransportError::Unreachable | TransportError::NotSent)
            ) {
                batch.known_unsent.lock().unwrap().insert(attempt);
                self.store
                    .tx(|db| db.finish_unsent(attempt, at, PendingReason::Unreachable))?;
                batch.known_unsent.lock().unwrap().remove(&attempt);
                continue;
            }
            let reply = Self::response(request_id, raw);
            self.store.tx(|db| {
                if !db.current(&node)? {
                    return Ok(());
                }
                let worker_id = node.worker_id;
                let Some(mut record) = db.batch_record(id)? else {
                    return Ok(());
                };
                // Classify the delivery even when cancellation owns the
                // state transition and its Stop has not yet returned.
                let result = match &reply {
                    Ok(AgentReply::Launched { container, .. })
                        if confirmed(container)
                            && record.attempts.last().is_some_and(|a| {
                                a.id == attempt && a.worker_id == worker_id && matches(a, container)
                            }) =>
                    {
                        Ok(container)
                    }
                    Err(reason) => Err(*reason),
                    _ => Err(PendingReason::InventoryConflict),
                };
                let refusal = result.err().filter(|reason| {
                    retryable_refusal(*reason)
                        || matches!(reason, PendingReason::Policy | PendingReason::Disabled)
                });
                if (result.is_err() && refusal.is_none())
                    || schedule::blocked_by_attempt(
                        &worker_id,
                        std::slice::from_ref(&record),
                        &BTreeSet::new(),
                    )
                {
                    blocked.insert(worker_id);
                }
                if !dispatching(&record, attempt) {
                    if let (Ok(c), Some(receipt)) = (result, receipt) {
                        db.record_timing(&mut record, container_timing(c, receipt))?;
                    }
                    return Ok(());
                }
                if let Some(reason) = refusal {
                    let refusals = record
                        .attempts
                        .iter()
                        .filter(|a| a.refusal.is_some())
                        .count();
                    let requeue = retryable_refusal(reason)
                        && refusals < self.settings.max_launch_refusals as usize
                        && attempt.number < u32::MAX;
                    let state = if requeue {
                        JobState::Queued
                    } else {
                        JobState::Failed
                    };
                    record.change(state, AttemptState::Failed)?;
                    record.attempts.last_mut().unwrap().refusal = Some(reason);
                    record.job.pending = requeue.then_some(reason);
                    return db.save(&record, at, Some(reason));
                }
                observe(&db, &mut record, result, receipt, at)
            })?;
            drop(_order);
            if matches!(reply, Err(PendingReason::ArtifactMissing))
                && let Some(key) = snapshot
            {
                #[cfg(target_os = "linux")]
                self.artifact_missing(key.0, key.1.clone());
                missing.insert(key);
            }
        }
        Ok(())
    }

    fn stop(&self, record: Record, route: &JobNode) -> ApiResult<Job> {
        let attempt = record
            .active()
            .ok_or_else(|| ApiError::internal("missing cancel attempt"))?;
        if !self.current(route) {
            return Err(ApiError::unavailable("obsolete stop enrollment"));
        }
        let response = self.timed_call(
            route,
            AgentCommand::Stop {
                attempt: attempt.id,
                digest: attempt.digest.clone(),
                grace_period: record.job.resolved.spec.grace_period,
            },
        );
        let now = (self.clock)();
        self.store.tx(|db| {
            if !db.current(route)? {
                return Err(ApiError::unavailable("obsolete stop reply").into());
            }
            let mut current = db.get(record.job.id)?;
            if current.attempts.last().map(|a| a.id) != Some(attempt.id) {
                return Ok(current.job);
            }
            let owns_state = current.job.state == JobState::CancelRequested
                && db.resolving(record.job.id)?.is_none();
            if matches!(response, Ok((AgentReply::StorageFull, ..))) {
                eprintln!(
                    "tracti jobs: worker storage full, stop pending for job {}",
                    attempt.id.job.0
                );
            }
            let failure = response
                .as_ref()
                .err()
                .copied()
                .unwrap_or(PendingReason::InventoryConflict);
            let a = current.attempts.last_mut().unwrap();
            if let Ok((
                AgentReply::Stopped {
                    attempt: stopped,
                    started_at,
                    exit,
                    ..
                },
                receipt,
                _order,
            )) = response
                && stopped == attempt.id
            {
                let timing = Observation {
                    receipt,
                    started_at,
                    exit,
                };
                if !owns_state {
                    db.record_timing(&mut current, timing)?;
                    return Ok(current.job);
                }
                current.finish_cancel(AttemptState::Cancelled)?;
                db.save_observation(&mut current, now, timing)?;
            } else if owns_state && a.state != AttemptState::Uncertain {
                a.state = crate::attempt_transition(a.state, AttemptState::Uncertain)?;
                db.save(&current, now, Some(failure))?;
            }
            Ok(current.job)
        })
    }

    fn fence(
        &self,
        route: &JobNode,
        attempt: &Attempt,
        grace_period: u32,
    ) -> ApiResult<(Observation, std::sync::MutexGuard<'_, ()>)> {
        let response = self.timed_call(
            route,
            AgentCommand::Fence {
                attempt: attempt.id,
                digest: attempt.digest.clone(),
                grace_period,
            },
        );
        match response {
            Ok((
                AgentReply::Fenced {
                    attempt: id,
                    digest,
                    started_at,
                    exit,
                    ..
                },
                receipt,
                order,
            )) if id == attempt.id && digest == attempt.digest => Ok((
                Observation {
                    receipt,
                    started_at,
                    exit,
                },
                order,
            )),
            Ok((AgentReply::StorageFull, ..)) => {
                eprintln!(
                    "tracti jobs: worker storage full, fence pending for job {}",
                    attempt.id.job.0
                );
                Err(ApiError::unavailable(
                    "worker storage full, fence unconfirmed",
                ))
            }
            _ => Err(ApiError::unavailable(
                "worker did not confirm the attempt fence",
            )),
        }
    }

    fn probe_loss(&self, id: AttemptId) -> ApiResult<(JobNode, LossEvidence)> {
        let snapshot = self.store.read(|db| db.get(id.job))?;
        let attempt = current_uncertain(&snapshot, id)?;
        let node = self.enrolled(&attempt.node, &attempt.worker_id)?;
        let _slot = self.worker_slot(&node.ssh)?;
        let worker = self
            .route(&node)
            .ok_or_else(|| ApiError::unavailable("no worker to probe"))?;
        let hello = self
            .prepare(Some(&attempt.worker_id), AgentCommand::Hello)
            .map_err(|_| ApiError::unavailable("invalid worker probe"))?;
        let evidence = worker
            .loss_evidence(hello)
            .filter(|_| self.current(&node))
            .ok_or_else(|| {
                ApiError::invalid(
                    "forced resolution requires an unreachable worker with classified evidence",
                )
            })?;
        Ok((node, evidence))
    }
    fn force_loss(&self, id: AttemptId, expected: Option<LossEvidence>) -> ApiResult<Job> {
        let (node, evidence) = self.probe_loss(id)?;
        if expected.is_some_and(|e| e != evidence) {
            return Err(ApiError::invalid("loss evidence changed, confirm again"));
        }
        self.changed(self.finish_resolution(id, &node, Some(evidence), None))
    }

    fn finish_resolution(
        &self,
        id: AttemptId,
        node: &JobNode,
        evidence: Option<LossEvidence>,
        observation: Option<Observation>,
    ) -> ApiResult<Job> {
        let now = (self.clock)();
        self.store.tx(|db| {
            let mut record = db.get(id.job)?;
            if !db.current(node)? {
                return Err(ApiError::unavailable("enrollment changed").into());
            }
            if let Err(err) = current_uncertain(&record, id) {
                if let Some(timing) = observation
                    && record.attempts.last().is_some_and(|a| a.id == id)
                {
                    db.record_timing(&mut record, timing)?;
                }
                // Commit any evidence, but the stale resolution still fails.
                return Ok(Err(err));
            }
            if evidence.is_some() {
                record.change(JobState::ForcedLost, AttemptState::ForcedLost)?;
            } else {
                record.change(JobState::ManuallyLost, AttemptState::ManuallyLost)?;
            }
            let a = record.attempts.last_mut().unwrap();
            a.fence_pending = evidence.is_some();
            if let Some(observation) = observation {
                db.save_observation(&mut record, now, observation)?;
            } else {
                db.save(&record, now, None)?;
            }
            if let Some(e) = evidence {
                db.record_evidence(id.job, &e)?;
            }
            Ok(Ok(record.job))
        })?
    }

    // A forced loss releases the submitter's slot but leaves a durable
    // fence obligation. Even an empty inventory cannot rule out late delivery.
    fn recover_forced(
        &self,
        fleet: &mut Fleet,
        mut pending: Option<&mut Pending>,
    ) -> ApiResult<()> {
        let forced = self.store.read(|db| {
            Ok(db
                .records()?
                .into_iter()
                .filter(|r| r.job.state == JobState::ForcedLost)
                .collect::<Vec<_>>())
        })?;
        let mut refresh = BTreeSet::new();
        for record in forced {
            if self.stopping() {
                return Ok(());
            }
            let a = record.attempts.last().unwrap();
            // The original name is historical. After a confirmed fence
            // the same worker can be enrolled again under a new route.
            let Some((route, inv)) = fleet.iter().find_map(|(name, sample)| {
                let inv = sample.inventory.as_ref().ok()?;
                (inv.capabilities.worker_id == a.worker_id).then_some((name, inv))
            }) else {
                continue;
            };
            let Ok(node) = self.enrolled(route, &a.worker_id) else {
                continue;
            };
            if node.generation != fleet[route].generation {
                continue;
            }
            if !a.fence_pending {
                if fleet[route].boundary.pending_fences.contains(&a.id)
                    || !inv
                        .containers
                        .iter()
                        .any(|c| matches(a, c) && c.exit.is_none())
                {
                    continue;
                }
                // A previously cleared fence was contradicted. Re-arm
                // before contacting the worker in case the reply is lost.
                self.update_forced(&node, a.id, true, None)?;
            }
            let grace = record.job.resolved.spec.grace_period;
            if let Some(tasks) = &mut pending {
                let attempt = a.clone();
                tasks.add(Action::Fence(a.id), move |q, node| {
                    if let Ok((observation, _order)) = q.fence(node, &attempt, grace) {
                        q.update_forced(node, attempt.id, false, Some(observation))?;
                    }
                    Ok(())
                });
                // Await a fresh sample after the background fence commits.
                fleet.get_mut(&node.name).unwrap().blocked = Some(PendingReason::InventoryConflict);
            } else if let Ok((observation, _order)) = self.fence(&node, a, grace) {
                self.update_forced(&node, a.id, false, Some(observation))?;
                refresh.insert((route.clone(), a.worker_id.clone()));
            }
        }
        for (node, worker_id) in refresh {
            let Ok(current) = self.enrolled(&node, &worker_id) else {
                continue;
            };
            if fleet[&node].generation != current.generation {
                continue;
            }
            let sample = self.inspect_node(&current, true)?;
            fleet.insert(node, sample);
        }
        Ok(())
    }

    fn update_forced(
        &self,
        node: &JobNode,
        id: AttemptId,
        pending: bool,
        observation: Option<Observation>,
    ) -> ApiResult<()> {
        let now = (self.clock)();
        self.store.tx(|db| {
            if !db.current(node)? {
                return Ok(());
            }
            let mut record = db.get(id.job)?;
            let a = record
                .attempts
                .last_mut()
                .filter(|a| a.id == id && a.state == AttemptState::ForcedLost)
                .ok_or_else(|| ApiError::internal("forced attempt changed"))?;
            a.fence_pending = pending;
            if let Some(observation) = observation {
                db.save_observation(&mut record, now, observation)
            } else {
                db.save(&record, now, None)
            }
        })
    }

    fn set_drain(&self, name: &str, draining: bool) -> ApiResult<JobNode> {
        self.store.tx(|db| {
            let mut node = db
                .nodes()?
                .into_iter()
                .find(|n| n.name == name)
                .ok_or_else(|| ApiError::not_found("unknown node"))?;
            node.draining = draining;
            db.put_node(&node)?;
            Ok(node_status(node, &db.records()?))
        })
    }
}

fn retain_current(fleet: &mut Fleet, nodes: &[JobNode]) {
    fleet.retain(|name, s| {
        nodes
            .iter()
            .any(|n| n.name == *name && n.generation == s.generation)
    })
}

fn current_uncertain(record: &Record, id: AttemptId) -> ApiResult<&Attempt> {
    record
        .active()
        .filter(|a| a.id == id && a.state == AttemptState::Uncertain)
        .ok_or_else(|| ApiError::invalid("only the current uncertain attempt can be resolved lost"))
}

fn existing_node(
    db: &crate::store::Db<'_>,
    input: &JobNodeInput,
) -> anyhow::Result<Option<JobNode>> {
    let Some(existing) = db.nodes()?.into_iter().find(|n| n.name == input.name) else {
        return Ok(None);
    };
    if existing.ssh != input.ssh || existing.command != input.command {
        return Err(
            ApiError::invalid("node already has a different destination or command").into(),
        );
    }
    Ok(Some(node_status(existing, &db.records()?)))
}

// Keep the reservation-derived block out of the persisted inspection result.
// It clears as soon as the last uncertain attempt is resolved.
fn node_status(mut node: JobNode, records: &[Record]) -> JobNode {
    node.fence_pending = records
        .iter()
        .flat_map(|r| &r.attempts)
        .any(|a| a.worker_id == node.worker_id && a.fence_pending);
    let mut held = Reservation {
        cpus: 0,
        memory: 0,
        devices: Vec::new(),
    };
    for a in records
        .iter()
        .filter_map(Record::active)
        .filter(|a| a.worker_id == node.worker_id)
    {
        held.cpus = held.cpus.saturating_add(a.reservation.cpus);
        held.memory = held.memory.saturating_add(a.reservation.memory);
        held.devices.extend_from_slice(&a.reservation.devices);
    }
    node.reserved = Some(held);
    if node.blocked.is_none()
        && schedule::blocked_by_attempt(&node.worker_id, records, &BTreeSet::new())
    {
        node.blocked = Some(PendingReason::InventoryConflict);
    }
    node
}

fn dispatching(record: &Record, attempt: AttemptId) -> bool {
    record.job.state == JobState::Dispatching && record.active().is_some_and(|a| a.id == attempt)
}

// Only a fenced capacity or missing-artifact refusal proves the script never ran and can
// safely be offered on a new attempt. Lost replies never take this edge.
fn retryable_refusal(reason: PendingReason) -> bool {
    use PendingReason::*;
    matches!(
        reason,
        Pressured | CpuPool | MemoryPool | FreeMemory | GpuEvidence | GpuBusy | ArtifactMissing
    )
}

// A confirmed exit can stand alone. A created container with neither
// endpoint and an indeterminate status still require reconciliation.
fn confirmed(c: &Container) -> bool {
    c.unconfirmed_status.is_none() && (c.started_at.is_some() || c.exit.is_some())
}

fn container_timing(c: &Container, receipt: Receipt) -> Observation {
    Observation {
        receipt,
        started_at: c.started_at,
        exit: c.exit.clone(),
    }
}

// Inventory timing is already durable. Launch timing commits with the
// transition when dispatch still owns it.
fn observe(
    db: &Db<'_>,
    record: &mut Record,
    observation: Result<&Container, PendingReason>,
    receipt: Option<Receipt>,
    now: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<()> {
    let observation = observation.and_then(|c| {
        if confirmed(c) {
            Ok(c)
        } else {
            Err(PendingReason::InventoryConflict)
        }
    });
    let (job, attempt) = match observation {
        Ok(c) => match &c.exit {
            None => (JobState::Running, AttemptState::Running),
            Some(exit) if exit.code == 0 && !exit.oom => {
                (JobState::Succeeded, AttemptState::Succeeded)
            }
            Some(_) => (JobState::Failed, AttemptState::Failed),
        },
        Err(_) => (JobState::Uncertain, AttemptState::Uncertain),
    };
    if record.job.state == job {
        return Ok(());
    }
    record.change(job, attempt)?;
    match (observation, receipt) {
        (Ok(c), Some(receipt)) => db.save_observation(record, now, container_timing(c, receipt)),
        (Ok(_), None) => db.save(record, now, None),
        (Err(reason), _) => db.save(record, now, Some(reason)),
    }
}

impl Orchestrator {
    fn list_nodes(&self, probe: bool) -> ApiResult<Vec<JobNode>> {
        self.evict_retired();
        let nodes = self.store.read(|db| {
            let records = db.records()?;
            Ok(db
                .nodes()?
                .into_iter()
                .map(|node| node_status(node, &records))
                .collect::<Vec<_>>())
        })?;
        if probe && self.local.is_some() {
            return self.for_nodes(nodes, |mut node| {
                if let Ok(_slot) = self.worker_slot(&node.ssh) {
                    self.probe(&mut node)?;
                } else {
                    node.blocked = Some(PendingReason::Unreachable);
                    node.probe = Some(NodeProbe::default());
                }
                Ok(node)
            });
        }
        Ok(nodes)
    }
}
impl JobsApi for Orchestrator {
    fn preflight(&self, request: &SubmitJob) -> ApiResult<Option<Job>> {
        if request.idempotency_key.trim().is_empty() {
            return Err(ApiError::invalid("idempotency_key required"));
        }
        let resolved = self.resolve_request(request)?;
        let job = self
            .store
            .read(|db| db.preflight(request, &resolved, self.settings.max_queued_per_submitter))?;
        #[cfg(target_os = "linux")]
        if job.is_none() && self.serving && self.local.is_some() {
            crate::host::check_scheduler(&self.directory)?;
        }
        Ok(job)
    }

    fn put_artifact(&self, chunk: &ArtifactChunk) -> ApiResult<()> {
        self.upload(chunk, &|_| true)
    }
    fn put_screened(&self, chunk: &ArtifactChunk, check: &dyn Fn(&[u8]) -> bool) -> ApiResult<()> {
        self.upload(chunk, check)
    }
    fn output_manifest(&self, attempt: AttemptId) -> ApiResult<OutputManifest> {
        self.manifest(attempt)
    }
    fn read_output(&self, attempt: AttemptId, query: &OutputQuery) -> ApiResult<OutputChunk> {
        self.output(attempt, query)
    }
    fn remove(&self, id: JobId) -> ApiResult<()> {
        if self.serving {
            return self.changed(self.store.tx(|db| db.request_removal(id)));
        }
        self.collect_job(id)?;
        self.changed(self.store.tx(|db| db.remove(id)))
    }

    fn submit_screened(
        &self,
        request: &SubmitJob,
        check: &dyn Fn(&[u8]) -> bool,
    ) -> ApiResult<Job> {
        // Idempotent recovery of an accepted job never stages a new archive.
        if let Some(job) = self.preflight(request)? {
            return Ok(job);
        }
        let _guard = request
            .artifact
            .as_ref()
            .map(|a| self.screen_archive(&a.sha256, check))
            .transpose()?;
        self.submit(request)
    }

    fn submit(&self, request: &SubmitJob) -> ApiResult<Job> {
        if request.idempotency_key.trim().is_empty() {
            return Err(ApiError::invalid("idempotency_key required"));
        }
        let resolved = self.resolve_request(request)?;
        let now = (self.clock)();
        self.changed(self.store.tx(|db| {
            // Recheck after archive screening and any wait for the writer.
            #[cfg(target_os = "linux")]
            if self.serving
                && self.local.is_some()
                && let Err(error) = crate::host::check_scheduler(&self.directory)
            {
                return db
                    .preflight(request, &resolved, self.settings.max_queued_per_submitter)?
                    .ok_or_else(|| error.into());
            }
            if self.local.is_some()
                && let Some(artifact) = &resolved.artifact
                && !self
                    .directory
                    .join("snapshots")
                    .join(&artifact.sha256)
                    .is_file()
                && db
                    .preflight(request, &resolved, self.settings.max_queued_per_submitter)?
                    .is_none()
            {
                return Err(ApiError::invalid("snapshot expired, retry submission").into());
            }
            db.submit(
                request,
                resolved,
                now,
                self.settings.max_queued_per_submitter,
            )
        }))
    }

    fn plan(&self, request: &SubmitJob) -> ApiResult<JobPlan> {
        let resolved = self.resolve_request(request)?;
        let mut fleet = self.inspect(Some(&resolved.spec.placement.nodes))?;
        let (nodes, records) = self.store.read(|db| {
            let nodes = db.nodes()?;
            retain_current(&mut fleet, &nodes);
            let records = db.records()?;
            for sample in fleet.values_mut() {
                if let Ok(inv) = &sample.inventory {
                    let stopped = db.stopped_since(sample.boundary.sequence)?;
                    let missing = records
                        .iter()
                        .filter_map(Record::active)
                        .filter(|a| {
                            a.worker_id == inv.capabilities.worker_id
                                && a.state != AttemptState::CancelRequested
                        })
                        .any(|a| {
                            !inv.containers.iter().any(|c| {
                                matches(a, c) && (confirmed(c) || c.unconfirmed_status.is_some())
                            })
                        });
                    if missing
                        || schedule::blocked_by_attempt(
                            &inv.capabilities.worker_id,
                            &records,
                            &sample.unconfirmed,
                        )
                        || schedule::check_inventory(inv, &records, &stopped) != Ok(false)
                    {
                        sample.blocked = Some(PendingReason::InventoryConflict);
                    }
                }
            }
            Ok((nodes, records))
        })?;
        let options = schedule::options(&resolved.spec, &nodes, &fleet, &records, None);
        let excluded = nodes
            .iter()
            .filter_map(|node| {
                let reason = schedule::options(
                    &resolved.spec,
                    std::slice::from_ref(node),
                    &fleet,
                    &records,
                    None,
                )
                .pending()?;
                Some((node.name.clone(), reason))
            })
            .collect();
        Ok(JobPlan {
            excluded,
            resolved,
            pending: options.pending(),
            candidates: options
                .fits
                .into_iter()
                .map(|(node, _)| node.name.clone())
                .collect(),
        })
    }

    fn stats(&self, query: &JobStatsQuery) -> ApiResult<JobStats> {
        self.store.read(|db| db.stats(query, (self.clock)()))
    }

    fn list(&self) -> ApiResult<Vec<Job>> {
        self.list_filtered(&JobListQuery::default())
    }

    fn list_filtered(&self, filter: &JobListQuery) -> ApiResult<Vec<Job>> {
        self.store.read(|db| db.list(filter))
    }

    fn get(&self, id: JobId) -> ApiResult<JobDetail> {
        self.store.read(|db| db.detail(id))
    }

    fn cancel(&self, id: JobId) -> ApiResult<Job> {
        let now = (self.clock)();
        let (record, changed) = self.store.tx(|db| {
            let mut record = db.get(id)?;
            if db.resolving(id)?.is_some() {
                return Err(ApiError::invalid("loss resolution pending").into());
            }
            let pending = record.job.state == JobState::CancelRequested;
            match record.job.state {
                JobState::Queued => {
                    record.job.state = job_transition(record.job.state, JobState::Cancelled)?;
                    record.job.pending = None;
                    // This event belongs to the queue alone. Leave any
                    // earlier attempts untouched in the database.
                    record.attempts.clear();
                }
                state if terminal(state) => return Ok((record, false)),
                JobState::CancelRequested => (),
                JobState::Uncertain => {
                    record.job.state =
                        job_transition(JobState::Uncertain, JobState::CancelRequested)?;
                }
                _ => record.change(JobState::CancelRequested, AttemptState::CancelRequested)?,
            }
            // The sender claims this exact marker under the same writer
            // lock. Once claimed, only an acknowledged stop can cancel.
            if let Some(a) = record.active()
                && db.take_delivery(a.id)?
            {
                record.finish_cancel(AttemptState::NotSent)?;
            } else if pending {
                return Ok((record, false));
            }
            db.save(&record, now, None)?;
            Ok((record, true))
        })?;
        if !changed {
            return Ok(record.job);
        }
        self.changed(
            if !self.serving && record.job.state == JobState::CancelRequested {
                let a = record.active().unwrap();
                let route = self.enrolled(&a.node, &a.worker_id)?;
                self.stop(record, &route)
            } else {
                Ok(record.job)
            },
        )
    }

    fn resolve_lost(&self, attempt: AttemptId) -> ApiResult<Job> {
        if self.serving {
            return self.changed(self.store.tx(|db| {
                let record = db.get(attempt.job)?;
                current_uncertain(&record, attempt)?;
                db.request_resolution(attempt)?;
                Ok(record.job)
            }));
        }
        let snapshot = self.store.read(|db| db.get(attempt.job))?;
        let a = current_uncertain(&snapshot, attempt)?;
        let node = self.enrolled(&a.node, &a.worker_id)?;
        let (observation, _order) =
            self.fence(&node, a, snapshot.job.resolved.spec.grace_period)?;
        self.changed(self.finish_resolution(attempt, &node, None, Some(observation)))
    }

    fn loss_evidence(&self, id: AttemptId) -> ApiResult<LossEvidence> {
        Ok(self.probe_loss(id)?.1)
    }
    fn confirm_loss(&self, id: AttemptId, expected: LossEvidence) -> ApiResult<Job> {
        self.force_loss(id, Some(expected))
    }
    fn force_resolve_lost(&self, attempt: AttemptId) -> ApiResult<Job> {
        self.force_loss(attempt, None)
    }

    fn logs(&self, id: JobId, query: &LogQuery) -> ApiResult<LogChunk> {
        if !(1..=MAX_CHUNK_BYTES).contains(&query.limit) {
            return Err(ApiError::invalid("log limit out of range"));
        }
        let (attempt, node, secret) = self.store.read(|db| {
            let record = db.get(id)?;
            let attempt = record
                .attempts
                .into_iter()
                .find(|a| a.id.number == query.attempt)
                .ok_or_else(|| ApiError::not_found("unknown attempt"))?;
            let node = db
                .nodes()?
                .into_iter()
                .find(|n| n.worker_id == attempt.worker_id)
                .ok_or_else(|| ApiError::unavailable("worker is no longer enrolled"))?;
            Ok((
                attempt.id,
                node,
                !record.job.resolved.spec.secrets.is_empty(),
            ))
        })?;
        let _slot = self.worker_slot(&node.ssh)?;
        match self.call(
            &node,
            AgentCommand::Logs {
                attempt,
                offset: query.offset,
                limit: query.limit,
            },
        ) {
            Ok(AgentReply::Logs(mut chunk)) if chunk.valid_for(query) => {
                // Older workers counted bytes outside the screened band.
                if secret {
                    chunk.total = None;
                }
                Ok(chunk)
            }
            Ok(AgentReply::SecretWithheld) => Err(ApiError::forbidden(
                "worker withheld logs containing a literal secret",
            )),
            Ok(AgentReply::NotFound) => Err(ApiError::not_found("worker has no such attempt")),
            Err(PendingReason::ProtocolMismatch) | Ok(_) => {
                Err(ApiError::unavailable("worker log protocol error"))
            }
            Err(_) => Err(ApiError::unavailable("log chunk unavailable")),
        }
    }

    fn nodes(&self) -> ApiResult<Vec<JobNode>> {
        self.list_nodes(false)
    }

    fn probe_nodes(&self) -> ApiResult<Vec<JobNode>> {
        self.list_nodes(true)
    }
    fn add_node(&self, input: &JobNodeInput) -> ApiResult<JobNode> {
        if self.local.is_some() && input.command.is_some() {
            return Err(ApiError::invalid("custom worker commands are forbidden"));
        }
        let name = input.name.as_str();
        if input.ssh.is_empty()
            || input.ssh.starts_with('-')
            || input.ssh.contains(char::is_whitespace)
            || input.ssh.contains('\0')
            || input
                .command
                .as_ref()
                .is_some_and(|cmd| cmd.trim().is_empty() || cmd.contains('\0'))
        {
            return Err(ApiError::invalid("invalid node destination or command"));
        }
        if !valid_node_name(name) {
            return Err(ApiError::invalid("invalid node name"));
        }
        if let Some(existing) = self.store.read(|db| existing_node(&db, input))? {
            return Ok(existing);
        }
        #[cfg(target_os = "linux")]
        if self.local.is_some() && input.ssh != "local" {
            if !crate::process::ssh::valid(&input.ssh) {
                return Err(ApiError::invalid(
                    "invalid SSH destination, expected USER@HOST",
                ));
            }
            if !self.directory.join(crate::process::ssh::KEY).is_file() {
                return Err(ApiError::invalid(
                    "create a dedicated key with tracti jobs key first",
                ));
            }
        }
        let _slot = self.worker_slot(&input.ssh)?;
        let worker = self
            .connection(name, &input.ssh, None)
            .ok_or_else(|| ApiError::unavailable("worker unavailable"))?;
        let mut info = NodeProbe::default();
        let send = |id: Option<&str>, command, info: &mut NodeProbe| {
            let req = self.prepare(id, command)?;
            Self::response(req.request_id, worker.diagnose(req, info))
        };
        let failed = |info: &NodeProbe, protocol: bool| {
            let fallback = if protocol && self.local.is_some() && input.ssh != "local" {
                NodeProbe::AGENT_ERROR
            } else if protocol {
                "worker hello or enrollment protocol error"
            } else {
                "worker unavailable"
            };
            let mut message = info.diagnostic.as_deref().unwrap_or(fallback).to_owned();
            if info.tailscale_ssh {
                message.push_str(". ");
                message.push_str(NodeProbe::TAILSCALE_NOTICE);
            }
            ApiError::unavailable(message)
        };
        let caps = match send(None, AgentCommand::Hello, &mut info) {
            Ok(AgentReply::Hello(caps)) => caps,
            Err(PendingReason::ControllerMismatch) => {
                return Err(ApiError::forbidden("worker refused enrollment"));
            }
            Err(PendingReason::Unreachable) => return Err(failed(&info, false)),
            _ => return Err(failed(&info, true)),
        };
        let worker_id = caps.worker_id;
        match send(Some(&worker_id), AgentCommand::Enroll, &mut info) {
            Ok(AgentReply::Enrolled) => {}
            Err(PendingReason::ControllerMismatch | PendingReason::Disabled) => {
                return Err(ApiError::forbidden("worker refused enrollment"));
            }
            Err(PendingReason::ProtocolMismatch) | Ok(_) => return Err(failed(&info, true)),
            _ => return Err(failed(&info, false)),
        }
        let now = (self.clock)();
        self.changed(self.store.tx(|db| {
            if let Some(existing) = existing_node(&db, input)? {
                if existing.worker_id != worker_id {
                    return Err(ApiError::invalid("node identity changed during enrollment").into());
                }
                return Ok(existing);
            }
            if db.nodes()?.iter().any(|n| n.worker_id == worker_id) {
                return Err(
                    ApiError::invalid("worker already enrolled under a different name").into(),
                );
            }
            let node = JobNode {
                capacity: None,
                reserved: None,
                fence_pending: false,
                generation: db.next_enrollment()?,
                probe: self.local.as_ref().map(|_| NodeProbe {
                    reachable: true,
                    protocol: Some(JOBS_AGENT_PROTOCOL),
                    enabled: Some(caps.enabled),
                    enrolled: Some(true),
                    docker: Some(caps.docker),
                    nvidia_runtime_registered: caps.nvidia_registered,
                    ..info
                }),
                name: name.into(),
                worker_id,
                ssh: input.ssh.clone(),
                command: input.command.clone(),
                draining: false,
                last_contact: Some(now),
                blocked: None,
            };
            db.put_node(&node)?;
            Ok(node_status(node, &db.records()?))
        }))
    }

    fn remove_node(&self, name: &str) -> ApiResult<()> {
        self.changed(self.store.tx(|db| db.remove_node(name)))?;
        self.evict_retired();
        Ok(())
    }
    fn drain(&self, name: &str) -> ApiResult<JobNode> {
        self.changed(self.set_drain(name, true))
    }
    fn resume(&self, name: &str) -> ApiResult<JobNode> {
        self.changed(self.set_drain(name, false))
    }
}

#[test]
fn scheduler_drop_unlocks_even_with_an_inherited_descriptor() {
    let dir = tempfile::tempdir().unwrap();
    let open = || {
        Orchestrator::open(
            dir.path(),
            OrchestratorSettings {
                controller_id: "scheduler".into(),
                max_queued_per_submitter: 1,
                max_running_per_submitter: 1,
                bypass_limit: 1,
                max_launch_refusals: 1,
            },
            BTreeMap::new(),
            Arc::new(chrono::Utc::now),
        )
        .unwrap()
    };
    let first = open();
    first.tick().unwrap();
    // try_clone shares the open file description just as fork does.
    let inherited = first.scheduler.try_clone().unwrap();
    let next = open();
    assert!(next.tick().is_err());
    drop(first);
    next.tick().unwrap();
    drop(inherited);
}
