//! Deterministic placement over one inventory snapshot plus durable reservations.
use crate::{
    Held, admit,
    store::{Cursors, InventoryBoundary, Record},
};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Arc,
};
use tracti_model::jobs::*;

pub(crate) type Fleet = BTreeMap<String, Sample>;

pub(crate) struct Sample {
    pub received: Option<chrono::DateTime<chrono::Utc>>,
    pub generation: i64,
    pub boundary: InventoryBoundary,
    pub inventory: Result<Inventory, PendingReason>,
    // Shared with this sample's deliveries for the pre-send reservation check.
    pub unconfirmed: Arc<BTreeSet<AttemptId>>,
    // Retain the static resource facts even when placement is blocked.
    pub blocked: Option<PendingReason>,
    pub artifacts: BTreeMap<String, Result<(), PendingReason>>,
}

impl Sample {
    pub fn usable(&self) -> Result<&Inventory, PendingReason> {
        if let Some(reason) = self.blocked {
            return Err(reason);
        }
        self.inventory.as_ref().map_err(|reason| *reason)
    }
}

pub(crate) fn matches(a: &Attempt, c: &Container) -> bool {
    a.id == c.attempt
        && a.id.container_name() == c.name
        && a.digest == c.digest
        && a.reservation == c.reservation
}

// An unreserved but verified row blocks placement only. Identity conflicts
// also invalidate reconciliation of the snapshot.
pub(crate) fn check_inventory(
    inventory: &Inventory,
    records: &[Record],
    stopped_since_inspection: &BTreeSet<AttemptId>,
) -> Result<bool, PendingReason> {
    let mut seen = BTreeSet::new();
    let mut unreserved = false;
    for c in &inventory.containers {
        let Some(record) = records.iter().find(|r| r.job.id == c.attempt.job) else {
            return Err(PendingReason::InventoryConflict);
        };
        let Some(a) = record.attempts.last() else {
            return Err(PendingReason::InventoryConflict);
        };
        if !seen.insert(c.attempt)
            || a.refusal.is_some()
            || a.state == AttemptState::NotSent
            || a.worker_id != inventory.capabilities.worker_id
            || !matches(a, c)
        {
            return Err(PendingReason::InventoryConflict);
        }
        if record.active().is_none() {
            // Forced loss releases the reservation before the worker stops
            // the container. A later acknowledgement can supersede this row.
            if c.unconfirmed_status.is_some() || (a.fence_pending && c.exit.is_none()) {
                unreserved = true;
            } else if c.exit.is_none() && !stopped_since_inspection.contains(&c.attempt) {
                return Err(PendingReason::InventoryConflict);
            }
        }
    }
    Ok(unreserved)
}

// Only a verified inventory can account for an uncertain attempt. Conversely,
// every unconfirmed row needs its full reservation through the final send.
pub(crate) fn blocked_by_attempt(
    worker_id: &str,
    records: &[Record],
    unconfirmed: &BTreeSet<AttemptId>,
) -> bool {
    let mut held = 0;
    for record in records {
        let Some(a) = record.attempts.last().filter(|a| a.worker_id == worker_id) else {
            continue;
        };
        if a.fence_pending {
            return true;
        }
        if unconfirmed.contains(&a.id) && record.active().is_some() {
            held += 1;
        } else if a.state == AttemptState::Uncertain {
            return true;
        }
    }
    held != unconfirmed.len()
}

pub(crate) struct Options<'a> {
    pub fits: Vec<(&'a JobNode, Reservation)>,
    reason: PendingReason,
    /// Nodes on which draining current reservations would suffice.
    pub can_drain: Vec<&'a JobNode>,
}

impl Options<'_> {
    // Prefer an actionable reason on a viable node over the status of
    // another machine. Equal priorities retain the first node's reason.
    fn consider(&mut self, reason: PendingReason) {
        fn rank(reason: PendingReason) -> u8 {
            use PendingReason::*;
            match reason {
                NoEligibleNode => 0,
                AwaitingTick => 1,
                Unreachable | Draining | Disabled | ControllerMismatch | ProtocolMismatch => 2,
                Policy | ArtifactMissing => 3,
                GpuEvidence | InventoryConflict => 4,
                CpuPool | MemoryPool | FreeMemory | GpuBusy | Pressured => 5,
                SubmitterLimit | BypassLimit => 6,
            }
        }
        if rank(reason) > rank(self.reason) {
            self.reason = reason;
        }
    }

    pub fn pending(&self) -> Option<PendingReason> {
        self.fits.is_empty().then_some(self.reason)
    }
}

pub(crate) fn options<'a>(
    spec: &JobSpec,
    nodes: &'a [JobNode],
    fleet: &Fleet,
    records: &[Record],
    required: Option<&SourceArtifact>,
) -> Options<'a> {
    let mut out = Options {
        fits: vec![],
        reason: PendingReason::NoEligibleNode,
        can_drain: vec![],
    };
    for node in nodes {
        let name = &node.name;
        if !spec.placement.nodes.is_empty() && !spec.placement.nodes.contains(name) {
            continue;
        }
        if let Some(sample) = fleet.get(name)
            && let Ok(inv) = &sample.inventory
        {
            if node.worker_id != inv.capabilities.worker_id {
                out.consider(PendingReason::ProtocolMismatch);
                continue;
            }
            if !crate::admission::possible(spec, &inv.capabilities, &inv.evidence) {
                continue;
            }
        }
        if node.draining {
            out.consider(PendingReason::Draining);
            continue;
        }
        let Some(sample) = fleet.get(name) else {
            out.consider(PendingReason::AwaitingTick);
            continue;
        };
        let inv = match sample.usable() {
            Ok(i) => i,
            Err(reason) => {
                out.consider(reason);
                continue;
            }
        };
        // A missing or failed transfer cannot be fixed by draining the node.
        // A concurrent submission may have missed this staging pass.
        if let Some(artifact) = required {
            match sample.artifacts.get(&artifact.sha256) {
                Some(Ok(())) => (),
                result => {
                    out.consider(
                        result
                            .copied()
                            .and_then(Result::err)
                            .unwrap_or(PendingReason::AwaitingTick),
                    );
                    continue;
                }
            }
        }
        let held = records
            .iter()
            .filter_map(Record::active)
            .filter(|a| a.worker_id == node.worker_id)
            .map(|a| {
                let resident = inv
                    .containers
                    .iter()
                    .find(|c| matches(a, c) && c.unconfirmed_status.is_none())
                    .and_then(|c| c.resident);
                Held {
                    reservation: &a.reservation,
                    resident,
                }
            })
            .collect::<Vec<_>>();
        match admit(spec, &inv.capabilities, &inv.evidence, &held) {
            Ok(reservation) => out.fits.push((node, reservation)),
            Err(reason) => {
                out.consider(reason);
                let mut drained = inv.evidence.clone();
                for h in &held {
                    drained.free_memory = drained
                        .free_memory
                        .saturating_add(h.resident.unwrap_or(0).min(h.reservation.memory));
                }
                // For bypass protection alone, discount VRAM occupied by
                // a managed holder. Never manufacture missing device evidence.
                for device in &mut drained.devices {
                    if device.free_vram.is_some()
                        && device.free_vram <= device.total_vram
                        && held
                            .iter()
                            .any(|h| h.reservation.devices.contains(&device.uuid))
                    {
                        device.free_vram = device.total_vram;
                    }
                }
                if admit(spec, &inv.capabilities, &drained, &[]).is_ok() {
                    out.can_drain.push(node);
                }
            }
        }
    }
    out
}

fn project(job: &Job) -> &str {
    job.resolved
        .spec
        .project
        .as_deref()
        .unwrap_or(&job.context.project)
}

fn order(records: &[Record], cursors: &Cursors, limit: u32) -> Vec<usize> {
    let mut classes = BTreeMap::<Priority, BTreeMap<&str, VecDeque<usize>>>::new();
    for (i, r) in records
        .iter()
        .enumerate()
        .filter(|(_, r)| r.job.state == JobState::Queued)
    {
        classes
            .entry(r.job.resolved.spec.priority)
            .or_default()
            .entry(project(&r.job))
            .or_default()
            .push_back(i);
    }
    let mut order = vec![];
    for (priority, projects) in classes {
        let mut projects = projects.into_iter().collect::<VecDeque<_>>();
        if let Some(cursor) = cursors.get(&priority) {
            let n = projects.partition_point(|(key, _)| *key <= cursor.as_str());
            projects.rotate_left(n);
        }
        let mut class = vec![];
        while let Some((p, mut queue)) = projects.pop_front() {
            class.push(queue.pop_front().unwrap());
            if !queue.is_empty() {
                projects.push_back((p, queue));
            }
        }
        // A protected job keeps its turn across ticks, even as the project
        // cursor advances. Break ties between protected jobs by submission id.
        class.sort_by_key(|&i| {
            let job = &records[i].job;
            if job.bypasses >= limit && job.bypasses > 0 {
                (false, job.id)
            } else {
                (true, JobId(0))
            }
        });
        order.extend(class);
    }
    order
}

/// Each decision immediately charges subsequent candidates for its full
/// reservation. The caller persists the whole batch before sending any launch.
pub(crate) fn schedule<'a>(
    records: &mut [Record],
    nodes: &'a [JobNode],
    fleet: &Fleet,
    cursors: &mut Cursors,
    settings: &OrchestratorSettings,
    now: chrono::DateTime<chrono::Utc>,
) -> tracti_model::api::ApiResult<Vec<(&'a JobNode, Launch)>> {
    let mut dispatches = vec![];
    let mut waiting = BTreeMap::<String, Vec<usize>>::new();
    for i in order(records, cursors, settings.bypass_limit) {
        let job = &records[i].job;
        let candidates = options(
            &job.resolved.spec,
            nodes,
            fleet,
            records,
            job.resolved.artifact.as_ref(),
        );
        if candidates.pending() == Some(PendingReason::NoEligibleNode) {
            records[i].job.pending = candidates.pending();
            continue;
        }
        let running = records
            .iter()
            .filter(|r| r.active().is_some() && r.job.context.submitter == job.context.submitter)
            .count();
        if running >= settings.max_running_per_submitter as usize {
            records[i].job.pending = Some(PendingReason::SubmitterLimit);
            continue;
        }
        let Some((node, reservation)) = candidates.fits.iter().find(|(candidate, _)| {
            !waiting.get(&candidate.name).is_some_and(|queue| {
                queue
                    .iter()
                    .any(|&j| records[j].job.bypasses >= settings.bypass_limit)
            })
        }) else {
            // An inspection still in flight is not a new placement
            // decision. Keep the last reason (initially AwaitingTick).
            let reason = candidates.pending().unwrap_or(PendingReason::BypassLimit);
            if reason != PendingReason::AwaitingTick {
                records[i].job.pending = Some(reason);
            }
            for candidate in candidates.can_drain {
                waiting.entry(candidate.name.clone()).or_default().push(i);
            }
            continue;
        };
        for &j in waiting.get(&node.name).into_iter().flatten() {
            records[j].job.bypasses = records[j].job.bypasses.saturating_add(1);
        }
        let record = &mut records[i];
        let job = &mut record.job;
        cursors.insert(job.resolved.spec.priority, project(job).to_owned());
        let id = AttemptId {
            job: job.id,
            number: record
                .attempts
                .last()
                .map_or(Some(1), |a| a.id.number.checked_add(1))
                .ok_or_else(|| tracti_model::ApiError::internal("attempt numbers exhausted"))?,
        };
        job.state = crate::job_transition(job.state, JobState::Dispatching)?;
        job.pending = None;
        record.attempts.push(Attempt {
            id,
            node: node.name.clone(),
            worker_id: node.worker_id.clone(),
            digest: job.resolved.digest.clone(),
            reservation: reservation.clone(),
            state: AttemptState::Dispatching,
            refusal: None,
            fence_pending: false,
            dispatched_at: now,
            started_at: None,
            exit: None,
        });
        dispatches.push((
            *node,
            Launch {
                attempt: id,
                resolved: job.resolved.clone(),
                reservation: reservation.clone(),
            },
        ));
    }
    Ok(dispatches)
}
