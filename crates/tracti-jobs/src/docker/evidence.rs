//! Only host-local observations count towards launch admission.
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    process::{Command, Stdio},
};
use tracti_model::jobs::*;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct Info {
    #[serde(rename = "OSType")]
    os_type: String,
    #[serde(rename = "NCPU")]
    pub cpus: u32,
    memory_limit: bool,
    swap_limit: bool,
    cpu_cfs_quota: bool,
    #[serde(rename = "CPUShares")]
    cpu_shares: bool,
    pids_limit: bool,
    pub runtimes: BTreeMap<String, serde::de::IgnoredAny>,
}

impl Info {
    pub fn usable(&self) -> bool {
        self.os_type == "linux"
            && self.cpus > 0
            && self.memory_limit
            && self.swap_limit
            && self.cpu_cfs_quota
            && self.cpu_shares
            && self.pids_limit
            && self.runtimes.contains_key("runc")
    }
}

fn field(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        (fields.next()? == key).then(|| fields.next()?.parse().ok())?
    })
}

pub(super) fn resident(pid: u32, id: &str) -> Option<u64> {
    // Credit anonymous memory only. Cache may already count as MemAvailable.
    // Never attribute a reused pid's cgroup to our reservation.
    let cgroups = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let path = cgroups.lines().find_map(|s| s.strip_prefix("0::/"))?;
    if path.split('/').any(|p| matches!(p, "." | ".."))
        || !path
            .split('/')
            .any(|p| p == id || p == format!("docker-{id}.scope"))
    {
        return None;
    }
    let stat = Path::new("/sys/fs/cgroup").join(path).join("memory.stat");
    field(&fs::read_to_string(stat).ok()?, "anon")
}

fn query(arg: &str) -> Option<String> {
    let out = Command::new("nvidia-smi")
        .args([arg, "--format=csv,noheader,nounits"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8(out.stdout).ok())?
}

fn devices(runtime: Option<bool>) -> Vec<GpuEvidence> {
    let Some(cards) = query("--query-gpu=uuid,memory.total,memory.free") else {
        return vec![];
    };
    let active = query("--query-compute-apps=gpu_uuid").and_then(|text| {
        text.lines()
            .map(|s| s.trim())
            .map(|s| s.starts_with("GPU-").then(|| s.to_owned()))
            .collect::<Option<BTreeSet<_>>>()
    });
    let mib = |s: &str| s.parse::<u64>().ok()?.checked_mul(1 << 20);
    cards
        .lines()
        .filter_map(|line| {
            let mut parts = line.split(',').map(str::trim);
            let uuid = parts.next()?;
            if !uuid.starts_with("GPU-") || uuid.len() > MAX_IDENTIFIER_BYTES {
                return None;
            }
            Some(GpuEvidence {
                uuid: uuid.into(),
                nvidia_runtime: runtime,
                outside_cuda: active.as_ref().map(|busy| busy.contains(uuid)),
                total_vram: mib(parts.next()?),
                free_vram: mib(parts.next()?),
            })
        })
        .collect()
}

pub(super) fn sample(runtime: Option<bool>) -> AdmissionEvidence {
    let devices = devices(runtime);
    let pressure = fs::read_to_string("/proc/pressure/memory").unwrap_or_default();
    let stalled = pressure.lines().find_map(|line| {
        line.strip_prefix("full avg10=")?
            .split_whitespace()
            .next()?
            .parse::<f64>()
            .ok()
    });
    let mem = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let free_memory = field(&mem, "MemAvailable:")
        .and_then(|n| n.checked_mul(1024))
        .unwrap_or(0);
    AdmissionEvidence {
        free_memory,
        pressured: free_memory == 0 || stalled.is_none_or(|pct| pct >= 1.0),
        devices,
    }
}
