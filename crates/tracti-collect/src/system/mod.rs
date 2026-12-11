//! This machine's resources: CPU, memory, swap, disk, load, uptime,
//! temperatures and GPUs ([`Sampler`]).
//!
//! CPU, memory, disk and sensors come from `sysinfo`; GPUs from
//! `nvidia-smi` (NVIDIA), sysfs (AMD on Linux) and `ioreg` (Apple). Every
//! source is best-effort: one that is missing or fails leaves its fields
//! empty and never fails a sample. Only aggregate numbers and hardware
//! model names are read: no process list, no command lines.

mod amd;
mod apple;
mod nvidia;

use chrono::Utc;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;
use sysinfo::{Components, CpuRefreshKind, Disks, MemoryRefreshKind, RefreshKind, System};
use tracti_model::{CpuStats, DiskStats, LoadAvg, MemStats, SystemSample};

pub use amd::read_amd;
pub use apple::parse_ioreg;
pub use nvidia::parse_nvidia_smi;

/// Longest a GPU tool may run.
const TOOL_TIMEOUT: Duration = Duration::from_secs(2);
/// Most output read from a GPU tool.
const TOOL_MAX: u64 = 256 * 1024;

/// Samples this machine. Keep one between samples: CPU usage is the
/// average since the previous sample.
pub struct Sampler {
    sys: System,
    components: Components,
    disks: Disks,
    primed: bool,
    home: Option<PathBuf>,
    /// `nvidia-smi` could not be started: don't try again.
    no_nvidia_smi: bool,
}

impl Default for Sampler {
    fn default() -> Self {
        Self::new()
    }
}

impl Sampler {
    pub fn new() -> Self {
        let sys = System::new_with_specifics(
            RefreshKind::nothing()
                .with_cpu(CpuRefreshKind::nothing().with_cpu_usage())
                .with_memory(MemoryRefreshKind::everything()),
        );
        Sampler {
            sys,
            components: Components::new_with_refreshed_list(),
            disks: Disks::new_with_refreshed_list(),
            primed: false,
            home: dirs::home_dir(),
            no_nvidia_smi: false,
        }
    }

    /// Read everything now. The first call waits about 200 ms so CPU usage
    /// has an interval to measure.
    pub fn sample(&mut self) -> SystemSample {
        if !self.primed {
            self.sys.refresh_cpu_usage();
            std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
            self.primed = true;
        }
        self.sys.refresh_cpu_usage();
        self.sys.refresh_memory();
        self.components.refresh(false);
        self.disks.refresh(false);

        let cpus = self.sys.cpus();
        let model = cpus
            .first()
            .map(|c| c.brand().trim().to_string())
            .filter(|b| !b.is_empty());
        let usage = self.sys.global_cpu_usage();
        let load = System::load_average();
        let temps: Vec<(String, f32)> = self
            .components
            .iter()
            .filter_map(|c| Some((c.label().to_string(), c.temperature()?)))
            .collect();
        let cpu = CpuStats {
            model,
            cores: cpus.len() as u32,
            usage_pct: (!cpus.is_empty() && usage.is_finite()).then_some(usage.clamp(0.0, 100.0)),
            load: (cfg!(unix) && load.one.is_finite()).then_some(LoadAvg {
                one: load.one as f32,
                five: load.five as f32,
                fifteen: load.fifteen as f32,
            }),
            temp_c: cpu_temp(&temps),
        };
        let memory = MemStats {
            used: self.sys.used_memory(),
            total: self.sys.total_memory(),
            swap_used: self.sys.used_swap(),
            swap_total: self.sys.total_swap(),
        };
        let disks: Vec<(PathBuf, u64, u64)> = self
            .disks
            .iter()
            .map(|d| {
                (
                    d.mount_point().to_path_buf(),
                    d.total_space(),
                    d.available_space(),
                )
            })
            .collect();
        let disk =
            self.home
                .as_deref()
                .and_then(|h| home_disk(h, &disks))
                .map(|(mount, total, avail)| DiskStats {
                    mount: mount.to_string_lossy().into_owned(),
                    used: total.saturating_sub(*avail),
                    total: *total,
                });
        let mut gpus = Vec::new();
        if !self.no_nvidia_smi {
            match run_tool(
                "nvidia-smi",
                &[
                    "--query-gpu=name,utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw",
                    "--format=csv,noheader,nounits",
                ],
            ) {
                Tool::Output(out) => gpus.extend(parse_nvidia_smi(&out)),
                Tool::Missing => self.no_nvidia_smi = true,
                Tool::Failed => {}
            }
        }
        if cfg!(target_os = "linux") {
            gpus.extend(read_amd(Path::new("/sys/class/drm")));
        }
        if cfg!(target_os = "macos")
            && let Tool::Output(out) = run_tool("ioreg", &["-r", "-d", "1", "-c", "IOAccelerator"])
        {
            gpus.extend(parse_ioreg(&out));
        }
        let uptime = System::uptime();
        SystemSample {
            at: Utc::now(),
            cpu,
            memory,
            disk,
            gpus,
            uptime_secs: (uptime > 0).then_some(uptime),
        }
    }
}

/// The CPU's temperature among sensor readings (`sysinfo` labels):
///
/// - AMD (`k10temp`, `zenpower`): `Tdie`, else `Tctl` (on some older
///   parts `Tctl` carries an offset; `Tdie` is the real one when present).
/// - Intel (`coretemp`): `Package id 0`, else the hottest core.
/// - Apple silicon: the hottest `PMU tdie*` (die sensors of the SoC).
/// - Raspberry Pi and other boards: `cpu_thermal`.
pub fn cpu_temp(temps: &[(String, f32)]) -> Option<f32> {
    let sane = |t: f32| t.is_finite() && t > 0.0 && t < 150.0;
    let temps: Vec<(&str, f32)> = temps
        .iter()
        .filter(|(_, t)| sane(*t))
        .map(|(l, t)| (l.as_str(), *t))
        .collect();
    let exact = |want: &[&str]| {
        want.iter()
            .find_map(|w| temps.iter().find(|(l, _)| l == w).map(|(_, t)| *t))
    };
    let hottest = |pred: &dyn Fn(&str) -> bool| {
        temps
            .iter()
            .filter(|(l, _)| pred(l))
            .map(|(_, t)| *t)
            .fold(None, |m: Option<f32>, t| Some(m.map_or(t, |m| m.max(t))))
    };
    exact(&[
        "k10temp Tdie",
        "zenpower Tdie",
        "k10temp Tctl",
        "zenpower Tctl",
        "coretemp Package id 0",
    ])
    .or_else(|| hottest(&|l| l.starts_with("coretemp Core")))
    .or_else(|| hottest(&|l| l.starts_with("PMU tdie")))
    .or_else(|| hottest(&|l| l.starts_with("cpu_thermal")))
}

/// The filesystem holding `home`: the mount point that is its longest
/// ancestor.
fn home_disk<'a>(home: &Path, disks: &'a [(PathBuf, u64, u64)]) -> Option<&'a (PathBuf, u64, u64)> {
    disks
        .iter()
        .filter(|(m, total, _)| *total > 0 && home.starts_with(m))
        .max_by_key(|(m, _, _)| m.components().count())
}

enum Tool {
    Output(String),
    /// Not installed.
    Missing,
    Failed,
}

/// Run a read-only tool: stdout only, bounded in size and time.
fn run_tool(program: &str, args: &[&str]) -> Tool {
    let mut child = match Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Tool::Missing,
        Err(_) => return Tool::Failed,
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Tool::Failed;
    };
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.take(TOOL_MAX).read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    let out = rx.recv_timeout(TOOL_TIMEOUT);
    if !matches!(child.try_wait(), Ok(Some(_))) {
        let _ = child.kill();
    }
    match (out, child.wait()) {
        (Ok(out), Ok(status)) if status.success() => {
            Tool::Output(String::from_utf8_lossy(&out).into_owned())
        }
        _ => Tool::Failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(l: &str, v: f32) -> (String, f32) {
        (l.to_string(), v)
    }

    #[test]
    fn cpu_temp_picks_the_package_sensor() {
        // A Ryzen 9950X3D desktop: Tctl, two CCDs, board and NVMe sensors.
        let amd = [
            t("gigabyte_wmi temp3", 85.0),
            t("k10temp Tccd1", 65.5),
            t("k10temp Tctl", 70.4),
            t("nvme Composite X", 45.0),
            t("it8696_a1040507 temp6", -55.0),
        ];
        assert_eq!(cpu_temp(&amd), Some(70.4));
        let mut with_tdie = amd.to_vec();
        with_tdie.push(t("k10temp Tdie", 60.0));
        assert_eq!(cpu_temp(&with_tdie), Some(60.0));
        let intel = [t("coretemp Core 0", 50.0), t("coretemp Core 1", 58.0)];
        assert_eq!(cpu_temp(&intel), Some(58.0));
        let intel_pkg = [t("coretemp Core 1", 58.0), t("coretemp Package id 0", 61.0)];
        assert_eq!(cpu_temp(&intel_pkg), Some(61.0));
        // M3 Pro: die sensors, others ignored.
        let apple = [
            t("PMU tdie1", 43.1),
            t("PMU tdie7", 44.9),
            t("PMU tdev2", 37.8),
            t("PMU tcal", 51.9),
            t("gas gauge battery", 23.7),
        ];
        assert_eq!(cpu_temp(&apple), Some(44.9));
        assert_eq!(cpu_temp(&[t("acpitz temp1", 16.8)]), None);
        assert_eq!(cpu_temp(&[]), None);
    }

    #[test]
    fn home_disk_is_the_longest_mount_above_home() {
        let d = |m: &str, total| (PathBuf::from(m), total, 1);
        let disks = [
            d("/", 100),
            d("/boot/efi", 10),
            d("/home", 50),
            d("/mnt/x", 5),
        ];
        let got = home_disk(Path::new("/home/me"), &disks).unwrap();
        assert_eq!(got.0, PathBuf::from("/home"));
        let got = home_disk(Path::new("/Users/me"), &disks).unwrap();
        assert_eq!(got.0, PathBuf::from("/"));
        assert!(home_disk(Path::new("/x"), &[d("/", 0)]).is_none());
    }

    #[test]
    fn sampling_this_machine_works() {
        let mut s = Sampler::new();
        let a = s.sample();
        assert!(a.memory.total > 0);
        assert!(a.cpu.cores > 0);
        assert!(a.cpu.usage_pct.is_some());
        let b = s.sample();
        assert!(b.at >= a.at);
    }
}
