//! Resolve only persisted destinations (or the explicit enrollment input).
use super::*;

#[cfg(target_os = "linux")]
use crate::process::ssh::{self, SshWorker};

#[cfg(target_os = "linux")]
#[derive(Default)]
pub(super) struct Remote {
    links: Mutex<BTreeMap<i64, Arc<SshWorker>>>,
    inspections: Mutex<BTreeMap<i64, Inspection>>,
    maintenance: Mutex<BTreeMap<i64, Arc<Mutex<Maintenance>>>>,
    deliveries: Mutex<BTreeMap<String, InFlight>>,
    distributed: std::sync::atomic::AtomicBool,
}

#[cfg(target_os = "linux")]
type Inspection = std::sync::mpsc::Receiver<ApiResult<Option<Sample>>>;
#[cfg(target_os = "linux")]
struct InFlight {
    ids: Vec<AttemptId>,
    handle: std::thread::JoinHandle<ApiResult<()>>,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Action {
    Stop(AttemptId),
    Fence(AttemptId),
    Collect(JobId),
    Stage(String),
}

type Outcome = Result<(), PendingReason>;
type Task = Box<dyn FnOnce(&Orchestrator, &JobNode) -> Outcome + Send>;

// Rebuild actions from current intents on each pass. Keep the last result
// for queued snapshots on this enrollment while a refresh is in flight.
#[derive(Default)]
pub(super) struct Pending {
    pub(super) actions: BTreeMap<Action, Task>,
    pub(super) staged: BTreeMap<String, Outcome>,
}

impl Pending {
    pub(super) fn add(
        &mut self,
        key: Action,
        f: impl FnOnce(&Orchestrator, &JobNode) -> ApiResult<()> + Send + 'static,
    ) {
        self.actions.insert(
            key,
            Box::new(move |q, n| f(q, n).map_err(|_| PendingReason::Unreachable)),
        );
    }
}

#[cfg(target_os = "linux")]
struct Active {
    handle: std::thread::JoinHandle<Outcome>,
    stale: bool,
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct Maintenance {
    inventory: Option<std::sync::mpsc::Receiver<ApiResult<Sample>>>,
    route_lost: bool,
    active: BTreeMap<Action, Active>,
    pending: Pending,
    last_collect: Option<Action>,
    last_stage: Option<Action>,
}

#[cfg(target_os = "linux")]
impl Maintenance {
    // A stalled inventory cannot delay a new cancellation. Keep one
    // inspection across passes with its original queue boundary.
    fn inspect(&mut self, owner: &Orchestrator, node: &JobNode) -> ApiResult<Option<Sample>> {
        use std::sync::mpsc::{self, RecvTimeoutError};
        // Only a successful inventory can have created active reservations
        // on this enrollment. Preserve the first-sample wake on a slow link.
        if node.probe.is_none() {
            return owner.inspect_node(node, true).map(Some);
        }
        if self.inventory.is_none() {
            let queue = Orchestrator(owner.0.clone());
            let n = node.clone();
            let (tx, rx) = mpsc::channel();
            std::thread::Builder::new()
                .name("jobs-inspect".into())
                .spawn(move || {
                    let _ = tx.send(queue.inspect_node(&n, true));
                })
                .map_err(ApiError::internal)?;
            self.inventory = Some(rx);
            self.route_lost = false;
        }
        let result = self.inventory.as_ref().unwrap();
        let reply = result.recv_timeout(std::time::Duration::from_millis(40));
        if matches!(reply, Err(RecvTimeoutError::Timeout)) {
            return Ok(None);
        }
        self.inventory = None;
        let sample = reply.map_err(|_| ApiError::internal("inspection interrupted"))??;
        Ok((!self.route_lost).then_some(sample))
    }

    fn poll(&mut self) -> &mut Pending {
        self.pending.actions.clear();
        for (key, task) in std::mem::take(&mut self.active) {
            if !task.handle.is_finished() {
                self.active.insert(key, task);
                continue;
            }
            let result = task
                .handle
                .join()
                .unwrap_or(Err(PendingReason::Unreachable));
            if let Action::Stage(hash) = key {
                if !task.stale {
                    self.pending.staged.insert(hash, result);
                }
            } else if result.is_err() {
                eprintln!("tracti jobs: worker action pending");
            }
        }
        &mut self.pending
    }

    fn ready(&mut self) -> Vec<(Action, Task)> {
        let mut ready = Vec::new();
        let mut collects = Vec::new();
        let mut stages = Vec::new();
        for (key, task) in std::mem::take(&mut self.pending.actions) {
            if self.active.contains_key(&key) {
                continue;
            }
            match key {
                Action::Stop(_) | Action::Fence(_) => &mut ready,
                Action::Collect(_) => &mut collects,
                Action::Stage(_) => &mut stages,
            }
            .push((key, task));
        }
        // A stage refresh every pass must not reset the collection cursor.
        let mut fill =
            |mut group: Vec<(Action, Task)>, last: &Option<Action>, kind: fn(&Action) -> bool| {
                let running = self
                    .active
                    .iter()
                    .filter(|(key, task)| kind(key) && !task.handle.is_finished())
                    .count();
                if let Some(cursor) = last {
                    let start = group.partition_point(|(key, _)| key <= cursor);
                    group.rotate_left(start);
                }
                ready.extend(group.into_iter().take(2 - running));
            };
        fill(collects, &self.last_collect, |k| {
            matches!(k, Action::Collect(_))
        });
        fill(stages, &self.last_stage, |k| matches!(k, Action::Stage(_)));
        ready
    }

    fn start(&mut self, owner: &Orchestrator, node: &JobNode) -> ApiResult<()> {
        for (key, task) in self.ready() {
            if owner.stopping() {
                break;
            }
            // Resolution can supersede cancellation while Stop is in flight.
            if let Action::Stop(id) | Action::Fence(id) = key
                && (self.active.contains_key(&Action::Stop(id))
                    || self.active.contains_key(&Action::Fence(id)))
            {
                continue;
            }
            let queue = Orchestrator(owner.0.clone());
            let route = node.clone();
            let wake_on_success = matches!(&key, Action::Stage(hash)
                if self.pending.staged.get(hash) != Some(&Ok(())));
            let handle = std::thread::Builder::new()
                .name("jobs-action".into())
                .spawn(move || {
                    let result = task(&queue, &route);
                    if wake_on_success && result.is_ok() {
                        crate::host::wake(&queue.directory);
                    }
                    result
                })
                .map_err(ApiError::internal)?;
            match &key {
                Action::Collect(_) => self.last_collect = Some(key.clone()),
                Action::Stage(_) => self.last_stage = Some(key.clone()),
                _ => (),
            }
            self.active.insert(
                key,
                Active {
                    handle,
                    stale: false,
                },
            );
        }
        Ok(())
    }
}

pub(super) struct Slot<'a>(&'a Mutex<BTreeMap<String, usize>>, String);
impl Drop for Slot<'_> {
    fn drop(&mut self) {
        let mut counts = self.0.lock().unwrap();
        let count = counts.get_mut(&self.1).unwrap();
        *count -= 1;
        if *count == 0 {
            counts.remove(&self.1);
        }
    }
}
impl Orchestrator {
    pub(super) fn worker_slot(&self, destination: &str) -> ApiResult<Option<Slot<'_>>> {
        if !self.serving {
            return Ok(None);
        }
        let mut counts = self.waiting.lock().unwrap();
        let count = counts.entry(destination.into()).or_default();
        if *count >= 2 {
            return Err(ApiError::unavailable("worker busy"));
        }
        *count += 1;
        Ok(Some(Slot(&self.waiting, destination.to_owned())))
    }

    pub(super) fn evict_retired(&self) {
        #[cfg(target_os = "linux")]
        if self.serving
            && let Ok(nodes) = self.store.read(|db| db.nodes())
        {
            self.remote
                .links
                .lock()
                .unwrap()
                .retain(|g, _| nodes.iter().any(|n| n.generation == *g));
        }
    }

    pub(super) fn route(&self, node: &JobNode) -> Option<Arc<dyn Worker>> {
        self.connection(&node.name, &node.ssh, Some(node))
    }

    pub(super) fn connection(
        &self,
        name: &str,
        ssh: &str,
        node: Option<&JobNode>,
    ) -> Option<Arc<dyn Worker>> {
        // Only Linux has process-backed routes. Other targets use the
        // injected worker map, keyed solely by node name.
        #[cfg(not(target_os = "linux"))]
        let _ = (ssh, node);
        #[cfg(target_os = "linux")]
        if let Some(local) = &self.local {
            if ssh == "local" {
                let mut worker =
                    crate::ProcessWorker::local(local.clone()).with_shutdown(self.shutdown.clone());
                worker.lease = node.map(|n| crate::process::Lease(self.store.clone(), n.clone()));
                return Some(Arc::new(worker));
            }
            if ssh::valid(ssh) {
                return Some(match node {
                    Some(node) => self.ssh_link(node),
                    None => Arc::new(SshWorker::new(
                        &self.directory,
                        ssh,
                        self.shutdown.clone(),
                        None,
                    )),
                });
            }
            return None;
        }
        self.workers.get(name).cloned()
    }

    #[cfg(target_os = "linux")]
    fn ssh_link(&self, node: &JobNode) -> Arc<SshWorker> {
        self.evict_retired();
        let mut links = self.remote.links.lock().unwrap();
        links
            .entry(node.generation)
            .or_insert_with(|| {
                Arc::new(SshWorker::new(
                    &self.directory,
                    &node.ssh,
                    self.shutdown.clone(),
                    Some(crate::process::Lease(self.store.clone(), node.clone())),
                ))
            })
            .clone()
    }

    pub(super) fn probe(&self, node: &mut JobNode) -> ApiResult<()> {
        let request = self
            .prepare(Some(&node.worker_id), AgentCommand::Hello)
            .map_err(|_| ApiError::internal("invalid probe"))?;
        let id = request.request_id;
        let mut probe = NodeProbe::default();
        if let Some(worker) = self.route(node)
            && let Ok(response) = worker.diagnose(request, &mut probe)
            && response.request_id == id
        {
            probe.reachable = true;
            probe.protocol = Some(response.protocol);
            match Self::response(id, Ok(response)) {
                Ok(AgentReply::Hello(c)) if c.worker_id == node.worker_id => {
                    probe.enabled = Some(c.enabled);
                    probe.docker = Some(c.docker);
                    probe.enrolled = c.enrolled;
                    probe.nvidia_runtime_registered = c.nvidia_registered;
                }
                Err(PendingReason::ControllerMismatch) => {
                    node.blocked = Some(PendingReason::ControllerMismatch);
                    probe.enrolled = Some(false);
                }
                Err(PendingReason::Unreachable) => {
                    node.blocked = Some(PendingReason::Unreachable);
                }
                _ => {
                    node.blocked = Some(PendingReason::ProtocolMismatch);
                    if node.ssh != "local" {
                        probe.diagnostic = Some(NodeProbe::AGENT_ERROR.into());
                    }
                }
            }
        } else {
            node.blocked = Some(PendingReason::Unreachable);
        }
        if !self.current(node) {
            return Err(ApiError::unavailable("stale probe"));
        }
        node.probe = Some(probe);
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn tick_inventory(&self) -> ApiResult<Fleet> {
        self.inspect(None)
    }

    pub(super) fn active_deliveries(&self) -> ApiResult<(bool, BTreeSet<AttemptId>)> {
        #[cfg(target_os = "linux")]
        if self.local.is_some() {
            if !self.remote.distributed.load(Ordering::Acquire)
                && self
                    .store
                    .read(|db| Ok(db.nodes()?.iter().any(|n| n.ssh != "local")))?
            {
                self.remote.distributed.store(true, Ordering::Release);
            }
            if self.remote.distributed.load(Ordering::Acquire) {
                let mut pending = self.remote.deliveries.lock().unwrap();
                let mut active = BTreeSet::new();
                let done: Vec<_> = pending
                    .iter()
                    .filter(|(_, v)| v.handle.is_finished())
                    .map(|(k, _)| k.clone())
                    .collect();
                for k in done {
                    pending
                        .remove(&k)
                        .unwrap()
                        .handle
                        .join()
                        .map_err(|_| ApiError::internal("dispatch interrupted"))??;
                }
                for group in pending.values() {
                    active.extend(group.ids.iter().copied());
                }
                return Ok((true, active));
            }
        }
        Ok((false, BTreeSet::new()))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn dispatch_background(&self, launches: Vec<Delivery>) -> ApiResult<()> {
        let mut groups: BTreeMap<String, Vec<Delivery>> = BTreeMap::new();
        for delivery in launches {
            groups
                .entry(delivery.0.worker_id.clone())
                .or_default()
                .push(delivery);
        }
        let mut pending = self.remote.deliveries.lock().unwrap();
        for (worker, group) in groups {
            if pending.contains_key(&worker) {
                return Err(ApiError::internal("overlapping dispatch"));
            }
            let queue = Orchestrator(self.0.clone());
            let ids = group.iter().map(|d| d.1).collect();
            let handle = std::thread::Builder::new()
                .name("jobs-dispatch".into())
                .spawn(move || {
                    let result = queue.deliver_batch(group);
                    crate::host::wake(&queue.directory);
                    result
                })
                .map_err(ApiError::internal)?;
            pending.insert(worker, InFlight { ids, handle });
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(super) fn artifact_missing(&self, generation: i64, hash: String) {
        let state = self
            .remote
            .maintenance
            .lock()
            .unwrap()
            .get(&generation)
            .cloned();
        if let Some(state) = state {
            let mut work = state.lock().unwrap();
            // A concurrent presence check may predate the launch refusal.
            // Let it finish in its own slot but discard the reply.
            if let Some(task) = work.active.get_mut(&Action::Stage(hash.clone())) {
                task.stale = true;
            }
            work.pending
                .staged
                .insert(hash, Err(PendingReason::ArtifactMissing));
        }
    }

    // Per-enrollment maintenance. No queue lock spans an agent reply.
    #[cfg(target_os = "linux")]
    fn sample_node(&self, node: &JobNode, delivering: bool) -> ApiResult<Option<Sample>> {
        if node.ssh == "local" {
            self.retry_stops(Some(node), None)?;
            self.expire(Some(node), true, None)?;
            let mut fleet = Fleet::from([(node.name.clone(), self.inspect_node(node, true)?)]);
            self.recover_forced(&mut fleet, None)?;
            self.stage_queued(&mut fleet, None)?;
            return Ok(fleet.remove(&node.name));
        }
        let state = self
            .remote
            .maintenance
            .lock()
            .unwrap()
            .entry(node.generation)
            .or_default()
            .clone();
        let mut work = state.lock().unwrap();
        let link = self.ssh_link(node);
        if !link.check_route() {
            // Mark cancellations uncertain, with no additional SSH children.
            // Drain but never use an older sample after losing the route.
            work.route_lost = true;
            self.retry_stops(Some(node), None)?;
            if delivering {
                return Ok(None);
            }
            return self.inspect_node(node, true).map(Some);
        }
        let sample = if delivering {
            None
        } else {
            work.inspect(self, node)?
        };
        let tasks = work.poll();
        self.retry_stops(Some(node), Some(tasks))?;
        self.expire(Some(node), true, Some(tasks))?;
        let mut fleet = Fleet::new();
        if let Some(sample) = sample {
            fleet.insert(node.name.clone(), sample);
            self.recover_forced(&mut fleet, Some(tasks))?;
            self.stage_queued(&mut fleet, Some(tasks))?;
        }
        // Inspect itself may have lost the link. Check before sending
        // several independent requests to a newly unreachable worker.
        if !tasks.actions.is_empty() && link.check_route() {
            work.start(self, node)?;
        }
        Ok(fleet.remove(&node.name))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn tick_inventory(&self) -> ApiResult<Fleet> {
        let nodes = self.store.read(|db| db.nodes())?;
        let mut pending = self.remote.inspections.lock().unwrap();
        pending.retain(|id, _| nodes.iter().any(|n| n.generation == *id));
        self.remote
            .links
            .lock()
            .unwrap()
            .retain(|id, _| nodes.iter().any(|n| n.generation == *id));
        self.remote
            .maintenance
            .lock()
            .unwrap()
            .retain(|id, _| nodes.iter().any(|n| n.generation == *id));
        let mut fleet = Fleet::new();
        let mut started = false;
        for node in &nodes {
            // Do not reconcile or schedule this worker against an inventory
            // captured before delivery completes.
            let delivering = self
                .remote
                .deliveries
                .lock()
                .unwrap()
                .contains_key(&node.worker_id);
            if delivering && node.ssh == "local" {
                continue;
            }
            if pending.contains_key(&node.generation) {
                continue;
            }
            let queue = Orchestrator(self.0.clone());
            let n = node.clone();
            let (tx, result) = std::sync::mpsc::channel();
            std::thread::Builder::new()
                .name("jobs-maintenance".into())
                .spawn(move || {
                    let sample = queue.sample_node(&n, delivering);
                    // Enrollment already woke the scheduler, but this first
                    // inspection may outlast the fleet grace period. Notify
                    // after sending, without making every poll self-trigger.
                    let first =
                        n.probe.is_none() && matches!(&sample, Ok(Some(s)) if s.inventory.is_ok());
                    if tx.send(sample).is_ok() && first {
                        crate::host::wake(&queue.directory);
                    }
                })
                .map_err(ApiError::internal)?;
            pending.insert(node.generation, result);
            started = true;
        }
        // A single fleet-wide grace period. Pending work is polled on later
        // ticks and never determines how long a healthy route must wait.
        let until = std::time::Instant::now() + std::time::Duration::from_millis(40);
        loop {
            pending.retain(|id, p| match p.try_recv() {
                Ok(Ok(Some(sample))) => {
                    if let Some(n) = nodes.iter().find(|n| n.generation == *id) {
                        fleet.insert(n.name.clone(), sample);
                    }
                    false
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => true,
                _ => false,
            });
            if !started
                || pending.is_empty()
                || !fleet.is_empty()
                || self.stopping()
                || std::time::Instant::now() >= until
            {
                return Ok(fleet);
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn serving_cache_drops_revoked_generations() {
    let directory = tempfile::tempdir().unwrap();
    let mut queue = Orchestrator::open(
        directory.path(),
        OrchestratorSettings {
            controller_id: "owner".into(),
            max_queued_per_submitter: 32,
            max_running_per_submitter: 8,
            bypass_limit: 1,
            max_launch_refusals: 1,
        },
        BTreeMap::new(),
        Arc::new(chrono::Utc::now),
    )
    .unwrap();
    queue.set_local("/usr/bin/false".into(), Arc::default());
    let serving = queue.serving();
    let other = Store::open(directory.path(), "owner").unwrap();
    for generation in 1..=2 {
        let node = JobNode {
            capacity: None,
            reserved: None,
            fence_pending: false,
            name: "box".into(),
            worker_id: "same".into(),
            ssh: "user@box".into(),
            generation,
            command: None,
            probe: None,
            draining: false,
            last_contact: None,
            blocked: None,
        };
        other.tx(|db| db.put_node(&node)).unwrap();
        drop(serving.route(&node).unwrap());
        assert_eq!(serving.remote.links.lock().unwrap().len(), 1);
        if generation == 1 {
            other.tx(|db| db.remove_node("box")).unwrap();
            assert!(serving.nodes().unwrap().is_empty());
        } else {
            serving.remove_node("box").unwrap();
        }
        assert!(serving.remote.links.lock().unwrap().is_empty());
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
