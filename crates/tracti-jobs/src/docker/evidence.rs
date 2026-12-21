//! Only host-local observations count towards launch admission.
use rustix::fs::{OFlags, fcntl_setfl};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    process::{Command, Stdio},
};
use std::{
    io::{ErrorKind, Read},
    time::{Duration, Instant},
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
    let path = group(&cgroups, id)?;
    let stat = Path::new("/sys/fs/cgroup").join(path).join("memory.stat");
    field(&fs::read_to_string(stat).ok()?, "anon")
}

fn group<'a>(cgroups: &'a str, id: &str) -> Option<&'a str> {
    let path = cgroups.lines().find_map(|s| s.strip_prefix("0::/"))?;
    if path.split('/').any(|p| matches!(p, "" | "." | ".."))
        || !path
            .split('/')
            .any(|p| p == id || p == format!("docker-{id}.scope"))
    {
        return None;
    }
    Some(path)
}

// Bound both elapsed time and the response size. A descendant retaining
// stdout must not make the caller block after the probe exits.
fn query(arg: &str, deadline: Instant) -> Option<String> {
    let mut child = Command::new("nvidia-smi")
        .args([arg, "--format=csv,noheader,nounits"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let result = (|| {
        let mut pipe = child.stdout.take()?;
        fcntl_setfl(&pipe, OFlags::NONBLOCK).ok()?;
        let mut bytes = Vec::new();
        let mut buf = [0; 8192];
        while Instant::now() < deadline && bytes.len() <= MAX_FRAME_BYTES {
            match pipe.read(&mut buf) {
                Ok(0) => {
                    if let Some(status) = child.try_wait().ok()? {
                        return status.success().then(|| String::from_utf8(bytes).ok())?;
                    }
                }
                Ok(n) => {
                    bytes.extend_from_slice(&buf[..n]);
                    continue;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(_) => return None,
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    })();
    if result.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn devices(runtime: Option<bool>) -> Vec<GpuEvidence> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let Some(cards) = query("--query-gpu=uuid,memory.total,memory.free", deadline) else {
        return vec![];
    };
    let active = query("--query-compute-apps=gpu_uuid", deadline).and_then(|text| {
        text.lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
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
    let mem = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    host(&mem, &pressure, devices)
}

fn host(mem: &str, pressure: &str, devices: Vec<GpuEvidence>) -> AdmissionEvidence {
    let stalled = pressure.lines().find_map(|line| {
        line.strip_prefix("full avg10=")?
            .split_whitespace()
            .next()?
            .parse::<f64>()
            .ok()
    });
    let free_memory = field(mem, "MemAvailable:")
        .and_then(|n| n.checked_mul(1024))
        .unwrap_or(0);
    AdmissionEvidence {
        free_memory,
        pressured: free_memory == 0 || stalled.is_none_or(|pct| !(0.0..1.0).contains(&pct)),
        devices,
    }
}

#[test]
fn proc_and_cgroup_fixtures_fail_closed() {
    let sample = |pct: &str| {
        host(
            "MemTotal: 222 kB\nMemAvailable: 100 kB",
            &format!("some avg10=1\nfull avg10={pct} avg60=0"),
            vec![],
        )
    };
    assert_eq!(sample("0.99").free_memory, 102400);
    assert!(!sample("0.99").pressured);
    assert_eq!(
        group("0::/slice/docker-abcd.scope", "abcd"),
        Some("slice/docker-abcd.scope")
    );
    assert_eq!(group("0::/docker/abcd", "abcd"), Some("docker/abcd"));
    assert_eq!(group("0::/docker/abcdef", "abcd"), None);
    assert_eq!(group("0::/docker/../abcd", "abcd"), None);
    assert_eq!(
        field("anon_thp 4\nfile 4096\nanon 8192", "anon"),
        Some(8192)
    );
    assert!(host("", "full avg10=0", vec![]).pressured);
    for pct in ["1", "NaN", "-inf", "inf", "-1", "garbage"] {
        assert!(sample(pct).pressured, "{pct}");
    }
}
