//! Resolve only persisted destinations (or the explicit enrollment input).
use super::*;

#[cfg(target_os = "linux")]
use crate::process::ssh::{self, SshWorker};

#[cfg(target_os = "linux")]
#[derive(Default)]
pub(super) struct Remote {
    links: Mutex<BTreeMap<i64, Arc<SshWorker>>>,
    inspections: Mutex<BTreeMap<i64, Inspection>>,
    deliveries: Mutex<BTreeMap<String, InFlight>>,
    distributed: std::sync::atomic::AtomicBool,
}

#[cfg(target_os = "linux")]
struct Inspection {
    removals: i64,
    result: std::sync::mpsc::Receiver<ApiResult<Sample>>,
}
#[cfg(target_os = "linux")]
struct InFlight {
    ids: Vec<AttemptId>,
    handle: std::thread::JoinHandle<ApiResult<()>>,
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
            let lease = node.map(|n| crate::process::Lease(self.store.clone(), n.clone()));
            if ssh == "local" {
                let mut worker =
                    crate::ProcessWorker::local(local.clone()).with_shutdown(self.shutdown.clone());
                worker.lease = lease;
                return Some(Arc::new(worker));
            }
            if ssh::valid(ssh) {
                let make = || {
                    Arc::new(SshWorker::new(
                        &self.directory,
                        ssh,
                        self.shutdown.clone(),
                        lease,
                    ))
                };
                let Some(node) = node else {
                    return Some(make());
                };
                self.evict_retired();
                let mut links = self.remote.links.lock().unwrap();
                let link = links.entry(node.generation).or_insert_with(make);
                return Some(link.clone());
            }
            return None;
        }
        self.workers.get(name).cloned()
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
    pub(super) fn tick_inventory(&self, _: i64) -> ApiResult<Fleet> {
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

    // Per-enrollment maintenance. No queue lock spans an agent reply.
    #[cfg(target_os = "linux")]
    fn sample_node(&self, node: &JobNode) -> ApiResult<Sample> {
        self.retry_stops(Some(node))?;
        self.expire(Some(node), true)?;
        let mut fleet = Fleet::from([(node.name.clone(), self.inspect_node(node, true)?)]);
        self.recover_forced(&mut fleet)?;
        self.stage_queued(&mut fleet)?;
        fleet
            .remove(&node.name)
            .ok_or_else(|| ApiError::unavailable("obsolete enrollment"))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn tick_inventory(&self, removals: i64) -> ApiResult<Fleet> {
        let nodes = self.store.read(|db| db.nodes())?;
        let mut pending = self.remote.inspections.lock().unwrap();
        pending.retain(|id, _| nodes.iter().any(|n| n.generation == *id));
        self.remote
            .links
            .lock()
            .unwrap()
            .retain(|id, _| nodes.iter().any(|n| n.generation == *id));
        let mut fleet = Fleet::new();
        let mut started = false;
        for node in &nodes {
            // Do not reconcile or schedule this worker against an inventory
            // captured before delivery completes.
            if self
                .remote
                .deliveries
                .lock()
                .unwrap()
                .contains_key(&node.worker_id)
            {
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
                    let sample = queue.sample_node(&n);
                    // Enrollment already woke the scheduler, but this first
                    // inspection may outlast the fleet grace period. Notify
                    // after sending, without making every poll self-trigger.
                    let first =
                        n.probe.is_none() && sample.as_ref().is_ok_and(|s| s.inventory.is_ok());
                    if tx.send(sample).is_ok() && first {
                        crate::host::wake(&queue.directory);
                    }
                })
                .map_err(ApiError::internal)?;
            pending.insert(node.generation, Inspection { removals, result });
            started = true;
        }
        // A single fleet-wide grace period. Pending work is polled on later
        // ticks and never determines how long a healthy route must wait.
        let until = std::time::Instant::now() + std::time::Duration::from_millis(40);
        loop {
            pending.retain(|id, p| match p.result.try_recv() {
                Ok(Ok(sample)) => {
                    if p.removals == removals
                        && let Some(n) = nodes.iter().find(|n| n.generation == *id)
                    {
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
