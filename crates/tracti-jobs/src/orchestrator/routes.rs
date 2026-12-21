//! Resolve only persisted destinations (or the explicit enrollment input).
use super::*;

#[cfg(target_os = "linux")]
use crate::process::ssh::{self, SshWorker};

#[cfg(target_os = "linux")]
#[derive(Default)]
pub(super) struct Remote {
    links: Mutex<BTreeMap<String, Arc<SshWorker>>>,
    inspections: Mutex<BTreeMap<String, Inspection>>,
}

#[cfg(target_os = "linux")]
struct Inspection {
    removals: i64,
    worker_id: String,
    ssh: String,
    result: std::sync::mpsc::Receiver<Sample>,
}

impl Orchestrator {
    pub(super) fn route(&self, name: &str, ssh: &str) -> Option<Arc<dyn Worker>> {
        let Some(local) = &self.local else {
            return self.workers.get(name).cloned();
        };
        if ssh == "local" {
            return Some(local.clone());
        }
        #[cfg(target_os = "linux")]
        if ssh::valid(ssh) {
            let mut links = self.remote.links.lock().unwrap();
            let link = links.entry(ssh.into()).or_insert_with(|| {
                Arc::new(SshWorker::new(&self.directory, ssh, self.shutdown.clone()))
            });
            return Some(link.clone());
        }
        None
    }

    pub(super) fn probe(&self, node: &mut JobNode) -> ApiResult<()> {
        let request = self
            .prepare(Some(&node.worker_id), AgentCommand::Hello)
            .map_err(|_| ApiError::internal("invalid probe"))?;
        let id = request.request_id;
        let mut probe = NodeProbe::default();
        if let Some(worker) = self.route(&node.name, &node.ssh)
            && let Ok(response) = worker.call(request)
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
                _ => node.blocked = Some(PendingReason::ProtocolMismatch),
            }
        } else {
            node.blocked = Some(PendingReason::Unreachable);
        }
        node.probe = Some(probe);
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn tick_inventory(&self, _: i64) -> ApiResult<Fleet> {
        self.inspect()
    }

    // A slow SSH inspection must not hold back a responsive route. Keep
    // one outstanding sample per node. While it is pending, omit that node
    // entirely (no new capacity and no inference about running attempts).
    // Consume a sample at most once and only for the same route, worker
    // and removal generation. An independent plan always inspects afresh.
    #[cfg(target_os = "linux")]
    pub(super) fn tick_inventory(&self, removals: i64) -> ApiResult<Fleet> {
        if self.local.is_none() {
            return self.inspect();
        }
        let nodes = self.store.read(|db| db.nodes())?;
        let mut pending = self.remote.inspections.lock().unwrap();
        pending.retain(|name, p| {
            nodes
                .iter()
                .any(|n| &n.name == name && n.worker_id == p.worker_id && n.ssh == p.ssh)
        });
        let previous: BTreeSet<_> = pending.keys().cloned().collect();
        for n in nodes.iter().filter(|n| n.ssh != "local") {
            if pending.contains_key(&n.name) {
                continue;
            }
            let Some(worker) = self.route(&n.name, &n.ssh) else {
                continue;
            };
            let req = self
                .prepare(Some(&n.worker_id), AgentCommand::Inspect)
                .map_err(|_| ApiError::internal("invalid inspect"))?;
            let sequence = self.store.read(|db| db.event_sequence())?;
            let expected = n.worker_id.clone();
            let (tx, result) = std::sync::mpsc::channel();
            std::thread::Builder::new()
                .name("jobs-inspect".into())
                .spawn(move || {
                    let inventory =
                        Self::response(req.request_id, worker.call(req)).and_then(|r| match r {
                            AgentReply::Inventory(inv)
                                if inv.capabilities.worker_id == expected =>
                            {
                                Ok(inv)
                            }
                            _ => Err(PendingReason::ProtocolMismatch),
                        });
                    let _ = tx.send(Sample {
                        sequence,
                        inventory,
                        blocked: None,
                        artifacts: Default::default(),
                    });
                })
                .map_err(ApiError::internal)?;
            pending.insert(
                n.name.clone(),
                Inspection {
                    removals,
                    worker_id: n.worker_id.clone(),
                    ssh: n.ssh.clone(),
                    result,
                },
            );
        }
        let mut fleet = Fleet::new();
        for n in nodes.iter().filter(|n| n.ssh == "local") {
            fleet.insert(n.name.clone(), self.inspect_node(&n.name, &n.worker_id)?);
        }
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            pending.retain(|name, p| match p.result.try_recv() {
                Ok(sample) => {
                    if p.removals == removals {
                        fleet.insert(name.clone(), sample);
                    }
                    false
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => true,
                Err(_) => false,
            });
            if pending.is_empty()
                || pending.keys().all(|name| previous.contains(name))
                || fleet.values().any(|s| s.inventory.is_ok())
                || self.stopping()
                || std::time::Instant::now() >= until
            {
                return Ok(fleet);
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
}
