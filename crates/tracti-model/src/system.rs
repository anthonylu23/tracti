//! System resources of each machine (`GET /v1/system`): CPU, memory, GPUs,
//! temperatures, disk, load and uptime.
//!
//! Each machine samples itself: interactive clients and `tracti serve`
//! every few seconds, `tracti sync export` once per export. A peer's latest
//! sample travels in the first batch it exports ([`crate::SyncBatch::system`]),
//! so a peer is as current as its last pull. Samples are aggregate numbers
//! and hardware model names only: no process list, no command lines.

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// One reading of a machine's resources.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SystemSample {
    pub at: DateTime<Utc>,
    pub cpu: CpuStats,
    pub memory: MemStats,
    /// The filesystem holding the home directory.
    #[serde(default)]
    pub disk: Option<DiskStats>,
    #[serde(default)]
    pub gpus: Vec<GpuStats>,
    #[serde(default)]
    pub uptime_secs: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CpuStats {
    /// e.g. `AMD Ryzen 9 9950X3D 16-Core Processor`, `Apple M3 Pro`.
    #[serde(default)]
    pub model: Option<String>,
    /// Logical cores.
    #[serde(default)]
    pub cores: u32,
    /// Busy share of all cores since the previous reading, 0–100.
    #[serde(default)]
    pub usage_pct: Option<f32>,
    /// Load average (Unix).
    #[serde(default)]
    pub load: Option<LoadAvg>,
    /// Package or die temperature.
    #[serde(default)]
    pub temp_c: Option<f32>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LoadAvg {
    pub one: f32,
    pub five: f32,
    pub fifteen: f32,
}

/// Bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MemStats {
    pub used: u64,
    pub total: u64,
    #[serde(default)]
    pub swap_used: u64,
    #[serde(default)]
    pub swap_total: u64,
}

/// Bytes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DiskStats {
    /// Mount point.
    pub mount: String,
    pub used: u64,
    pub total: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GpuVendor {
    Nvidia,
    Amd,
    Apple,
}

/// One GPU. Every reading is optional: drivers report different subsets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct GpuStats {
    pub name: String,
    pub vendor: GpuVendor,
    /// Busy share, 0–100.
    #[serde(default)]
    pub usage_pct: Option<f32>,
    /// Video memory in use, bytes (Apple: GPU allocations in shared memory).
    #[serde(default)]
    pub mem_used: Option<u64>,
    /// Dedicated video memory, bytes (absent for shared memory).
    #[serde(default)]
    pub mem_total: Option<u64>,
    #[serde(default)]
    pub temp_c: Option<f32>,
    #[serde(default)]
    pub power_w: Option<f32>,
}

/// A compact history point (percentages 0–100, temperatures in °C).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SystemPoint {
    pub at: DateTime<Utc>,
    #[serde(default)]
    pub cpu_pct: Option<f32>,
    #[serde(default)]
    pub mem_pct: Option<f32>,
    /// The primary GPU's.
    #[serde(default)]
    pub gpu_pct: Option<f32>,
    #[serde(default)]
    pub cpu_temp_c: Option<f32>,
    #[serde(default)]
    pub gpu_temp_c: Option<f32>,
}

/// `GET /v1/system`: one entry per known machine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MachineSystem {
    pub machine: String,
    /// Absent when the machine never reported (an older `tracti`).
    #[serde(default)]
    pub latest: Option<SystemSample>,
    /// Points since `history_from`, oldest first (empty unless asked).
    #[serde(default)]
    pub history: Vec<SystemPoint>,
}

/// `GET /v1/system` parameters.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SystemQuery {
    /// Only this machine.
    #[serde(default)]
    pub machine: Option<String>,
    /// Include history points from this time on (kept for 24 hours).
    #[serde(default)]
    pub history_from: Option<DateTime<Utc>>,
}

/// How long history points are kept.
pub const SYSTEM_HISTORY_HOURS: i64 = 24;

fn pct(used: u64, total: u64) -> Option<f32> {
    (total > 0).then_some((used as f64 / total as f64 * 100.0) as f32)
}

impl MemStats {
    pub fn pct(&self) -> Option<f32> {
        pct(self.used, self.total)
    }
    pub fn swap_pct(&self) -> Option<f32> {
        pct(self.swap_used, self.swap_total)
    }
}

impl DiskStats {
    pub fn pct(&self) -> Option<f32> {
        pct(self.used, self.total)
    }
}

impl GpuStats {
    /// Video memory in use, 0–100 (dedicated memory only).
    pub fn mem_pct(&self) -> Option<f32> {
        pct(self.mem_used?, self.mem_total?)
    }
}

impl SystemSample {
    /// The main GPU: the one with the most dedicated memory, else the
    /// first reported (an Apple GPU, an APU).
    pub fn primary_gpu(&self) -> Option<&GpuStats> {
        self.gpus
            .iter()
            .enumerate()
            .max_by_key(|(i, g)| (g.mem_total.unwrap_or(0), std::cmp::Reverse(*i)))
            .map(|(_, g)| g)
    }

    /// The other GPUs, in reported order.
    pub fn other_gpus(&self) -> impl Iterator<Item = &GpuStats> {
        let primary = self.primary_gpu().map(|g| g as *const GpuStats);
        self.gpus
            .iter()
            .filter(move |g| Some(*g as *const GpuStats) != primary)
    }

    /// The history point of this sample.
    pub fn point(&self) -> SystemPoint {
        let gpu = self.primary_gpu();
        SystemPoint {
            at: self.at,
            cpu_pct: self.cpu.usage_pct,
            mem_pct: self.memory.pct(),
            gpu_pct: gpu.and_then(|g| g.usage_pct),
            cpu_temp_c: self.cpu.temp_c,
            gpu_temp_c: gpu.and_then(|g| g.temp_c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gpu(name: &str, mem_total: Option<u64>) -> GpuStats {
        GpuStats {
            name: name.into(),
            vendor: GpuVendor::Nvidia,
            usage_pct: Some(10.0),
            mem_used: Some(1),
            mem_total,
            temp_c: None,
            power_w: None,
        }
    }

    fn sample(gpus: Vec<GpuStats>) -> SystemSample {
        SystemSample {
            at: Utc::now(),
            cpu: CpuStats::default(),
            memory: MemStats {
                used: 1,
                total: 4,
                ..Default::default()
            },
            disk: None,
            gpus,
            uptime_secs: None,
        }
    }

    #[test]
    fn primary_gpu_is_the_one_with_most_memory() {
        let s = sample(vec![gpu("igpu", Some(2)), gpu("dgpu", Some(16))]);
        assert_eq!(s.primary_gpu().unwrap().name, "dgpu");
        let others: Vec<_> = s.other_gpus().map(|g| g.name.as_str()).collect();
        assert_eq!(others, ["igpu"]);
        // Shared memory only: the first one.
        let s = sample(vec![gpu("a", None), gpu("b", None)]);
        assert_eq!(s.primary_gpu().unwrap().name, "a");
        assert!(sample(vec![]).primary_gpu().is_none());
        assert_eq!(s.point().mem_pct, Some(25.0));
    }
}
