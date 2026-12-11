//! NVIDIA GPUs from `nvidia-smi --query-gpu=name,utilization.gpu,
//! memory.used,memory.total,temperature.gpu,power.draw
//! --format=csv,noheader,nounits`: one line per GPU, e.g.
//! `NVIDIA GeForce RTX 5080, 100, 11053, 16303, 61, 247.35`. Memory is in
//! MiB; a field the driver cannot read is `[N/A]` (or `N/A`).

use tracti_model::{GpuStats, GpuVendor};

const MIB: f64 = 1024.0 * 1024.0;

pub fn parse_nvidia_smi(out: &str) -> Vec<GpuStats> {
    out.lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split(',').map(str::trim).collect();
            if f.len() < 6 || f[0].is_empty() {
                return None;
            }
            let num = |s: &str| s.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0);
            let mib = |s: &str| num(s).map(|v| (v * MIB) as u64);
            Some(GpuStats {
                name: f[0].to_string(),
                vendor: GpuVendor::Nvidia,
                usage_pct: num(f[1]).map(|v| v.min(100.0) as f32),
                mem_used: mib(f[2]),
                mem_total: mib(f[3]),
                temp_c: num(f[4]).map(|v| v as f32),
                power_w: num(f[5]).map(|v| v as f32),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_gpus_and_missing_fields() {
        let out = "NVIDIA GeForce RTX 5080, 100, 11053, 16303, 61, 247.35\n\
                   NVIDIA GeForce RTX 3060 Ti, 39, 5389, 8192, [N/A], N/A\n\
                   garbage\n";
        let g = parse_nvidia_smi(out);
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].name, "NVIDIA GeForce RTX 5080");
        assert_eq!(g[0].usage_pct, Some(100.0));
        assert_eq!(g[0].mem_used, Some(11053 * 1024 * 1024));
        assert_eq!(g[0].mem_total, Some(16303 * 1024 * 1024));
        assert_eq!(g[0].temp_c, Some(61.0));
        assert_eq!(g[0].power_w, Some(247.35));
        assert_eq!(g[1].temp_c, None);
        assert_eq!(g[1].power_w, None);
        assert!(parse_nvidia_smi("").is_empty());
    }
}
