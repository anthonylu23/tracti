use std::collections::BTreeSet;
use tracti_model::jobs::*;

/// Missing usage (including a pending start) gets no credit against growth.
pub struct Held<'a> {
    pub reservation: &'a Reservation,
    pub resident: Option<u64>,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_IDENTIFIER_BYTES
}

pub(crate) fn valid_capabilities(caps: &Capabilities) -> bool {
    valid_id(&caps.worker_id)
        && caps.gpu_devices.len() <= MAX_GPU_DEVICES
        && caps.gpu_devices.iter().all(|id| valid_id(id))
}

pub(crate) fn valid_evidence(live: &AdmissionEvidence) -> bool {
    live.devices.len() <= MAX_GPU_DEVICES
        && live.devices.iter().all(|d| {
            valid_id(&d.uuid)
                && d.name
                    .as_ref()
                    .is_none_or(|name| name.len() <= MAX_IDENTIFIER_BYTES)
        })
}

fn check_limits<'a>(
    spec: &JobSpec,
    caps: &Capabilities,
    live: &AdmissionEvidence,
    held: &[Held<'a>],
) -> Result<BTreeSet<&'a String>, PendingReason> {
    use PendingReason::*;
    if !valid_capabilities(caps) || !valid_evidence(live) {
        return Err(ProtocolMismatch);
    }
    if !caps.enabled || !caps.docker {
        return Err(Disabled);
    }
    if !caps.allowed_images.contains(&spec.image)
        || spec.volumes.iter().any(|v| {
            caps.volumes
                .get(&v.name)
                .is_none_or(|ro| *ro && !v.read_only)
        })
    {
        return Err(Policy);
    }
    if live.pressured {
        return Err(Pressured);
    }
    let r = &spec.resources;
    let mut cpus = u128::from(r.cpus);
    let mut limits = u128::from(r.memory);
    let mut required = limits + u128::from(caps.reserve);
    let mut busy = BTreeSet::new();
    for h in held {
        cpus += u128::from(h.reservation.cpus);
        limits += u128::from(h.reservation.memory);
        required += u128::from(h.reservation.memory.saturating_sub(h.resident.unwrap_or(0)));
        busy.extend(&h.reservation.devices);
    }
    if cpus > u128::from(caps.pool.cpus) {
        return Err(CpuPool);
    }
    if limits > u128::from(caps.pool.memory) {
        return Err(MemoryPool);
    }
    if required > u128::from(live.free_memory) {
        return Err(FreeMemory);
    }
    Ok(busy)
}

fn check_device(
    uuid: &str,
    live: &AdmissionEvidence,
    busy: &BTreeSet<&String>,
    min_free: u64,
) -> Result<(), PendingReason> {
    use PendingReason::*;
    let mut matching = live.devices.iter().filter(|d| d.uuid == uuid);
    let d = matching.next().ok_or(GpuEvidence)?;
    if uuid.is_empty()
        || matching.next().is_some()
        || d.nvidia_runtime != Some(true)
        || d.outside_cuda.is_none()
        || d.total_vram.is_none()
        || d.free_vram.is_none()
        || d.free_vram > d.total_vram
    {
        return Err(GpuEvidence);
    }
    if busy.contains(&d.uuid) || d.outside_cuda != Some(false) || d.free_vram < Some(min_free) {
        return Err(GpuBusy);
    }
    Ok(())
}

/// Only rule out known, permanent resource mismatches. Missing or
/// contradictory telemetry is an evidence problem, never proof of fit.
pub(crate) fn possible(spec: &JobSpec, caps: &Capabilities, live: &AdmissionEvidence) -> bool {
    let r = &spec.resources;
    if r.cpus > caps.pool.cpus
        || r.memory > caps.pool.memory
        || r.gpus as usize > caps.gpu_devices.len()
    {
        return false;
    }
    if r.min_free_vram == 0 {
        return true;
    }
    let suitable = caps
        .gpu_devices
        .iter()
        .filter(|id| {
            let mut samples = live.devices.iter().filter(|d| &d.uuid == *id);
            let total = samples.next().and_then(|d| d.total_vram);
            samples.next().is_some() || total.is_none_or(|n| n >= r.min_free_vram)
        })
        .count();
    suitable >= r.gpus as usize
}

/// The scheduler chooses devices in stable order.
pub fn admit(
    spec: &JobSpec,
    caps: &Capabilities,
    live: &AdmissionEvidence,
    held: &[Held<'_>],
) -> Result<Reservation, PendingReason> {
    if !possible(spec, caps, live) {
        return Err(PendingReason::NoEligibleNode);
    }
    let busy = check_limits(spec, caps, live, held)?;
    let r = &spec.resources;
    let mut devices = Vec::new();
    let mut missing = caps.gpu_devices.len() < r.gpus as usize;
    for uuid in &caps.gpu_devices {
        if devices.len() == r.gpus as usize {
            break;
        }
        match check_device(uuid, live, &busy, r.min_free_vram) {
            Ok(()) => devices.push(uuid.clone()),
            Err(PendingReason::GpuEvidence) => missing = true,
            Err(_) => {}
        }
    }
    if devices.len() < r.gpus as usize {
        return Err(if missing {
            PendingReason::GpuEvidence
        } else {
            PendingReason::GpuBusy
        });
    }
    Ok(Reservation {
        cpus: r.cpus,
        memory: r.memory,
        devices,
    })
}

/// Under the launch lock, check only the UUIDs in the committed reservation.
/// Availability of a different device cannot change that reservation.
pub(crate) fn validate_reservation(
    spec: &JobSpec,
    reservation: &Reservation,
    caps: &Capabilities,
    live: &AdmissionEvidence,
    held: &[Held<'_>],
) -> Result<(), PendingReason> {
    let r = &spec.resources;
    let devices = &reservation.devices;
    if reservation.cpus != r.cpus
        || reservation.memory != r.memory
        || devices.len() != r.gpus as usize
        || devices.iter().collect::<BTreeSet<_>>().len() != devices.len()
        || devices.iter().any(|id| !caps.gpu_devices.contains(id))
    {
        return Err(PendingReason::Policy);
    }
    let busy = check_limits(spec, caps, live, held)?;
    for uuid in devices {
        check_device(uuid, live, &busy, r.min_free_vram)?;
    }
    Ok(())
}
