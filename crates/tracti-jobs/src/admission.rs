use std::collections::BTreeSet;
use tracti_model::jobs::*;

/// Missing usage (including a pending start) gets no credit against growth.
pub struct Held<'a> {
    pub reservation: &'a Reservation,
    pub resident: Option<u64>,
}

/// Choose exclusive devices and check live headroom and the managed pool.
/// The scheduler uses this for planning. The worker repeats it under its lock.
pub fn admit(
    spec: &JobSpec,
    caps: &Capabilities,
    live: &AdmissionEvidence,
    held: &[Held<'_>],
) -> Result<Reservation, PendingReason> {
    use PendingReason::*;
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
    let mut devices = Vec::new();
    let mut missing = false;
    for uuid in &caps.gpu_devices {
        if devices.len() == r.gpus as usize {
            break;
        }
        if busy.contains(uuid) {
            continue;
        }
        let mut matches = live.devices.iter().filter(|d| &d.uuid == uuid);
        let Some(d) = matches.next() else {
            missing = true;
            continue;
        };
        if uuid.is_empty()
            || matches.next().is_some()
            || d.nvidia_runtime != Some(true)
            || d.outside_cuda.is_none()
            || d.free_vram.is_none()
        {
            missing = true;
        } else if d.outside_cuda == Some(false) && d.free_vram >= Some(r.min_free_vram) {
            devices.push(uuid.clone());
        }
    }
    if devices.len() < r.gpus as usize {
        return Err(if missing || caps.gpu_devices.len() < r.gpus as usize {
            GpuEvidence
        } else {
            GpuBusy
        });
    }
    Ok(Reservation {
        cpus: r.cpus,
        memory: r.memory,
        devices,
    })
}
