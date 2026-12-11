//! AMD GPUs on Linux, from the `amdgpu` driver's sysfs files under
//! `/sys/class/drm/card<N>/device/`: `vendor` (`0x1002`),
//! `gpu_busy_percent`, `mem_info_vram_used` and `mem_info_vram_total`
//! (bytes), and its hwmon's `temp1_input` (millidegrees, the `edge` sensor)
//! and `power1_average` or `power1_input` (microwatts). The driver names no
//! product, so the GPU is called `AMD Radeon`.

use std::path::Path;
use tracti_model::{GpuStats, GpuVendor};

pub fn read_amd(drm: &Path) -> Vec<GpuStats> {
    let Ok(entries) = std::fs::read_dir(drm) else {
        return Vec::new();
    };
    let mut cards: Vec<_> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            // `card0`, not connectors like `card0-DP-1`.
            let n: u32 = name.strip_prefix("card")?.parse().ok()?;
            Some((n, e.path().join("device")))
        })
        .collect();
    cards.sort();
    let read = |p: &Path| {
        std::fs::read_to_string(p)
            .ok()
            .map(|s| s.trim().to_string())
    };
    let num = |p: &Path| read(p)?.parse::<u64>().ok();
    cards
        .into_iter()
        .filter(|(_, dev)| read(&dev.join("vendor")).as_deref() == Some("0x1002"))
        .filter_map(|(_, dev)| {
            let usage = num(&dev.join("gpu_busy_percent"));
            let used = num(&dev.join("mem_info_vram_used"));
            let total = num(&dev.join("mem_info_vram_total"));
            // Not driven by amdgpu (no readings at all): skip.
            if usage.is_none() && total.is_none() {
                return None;
            }
            let hwmon = std::fs::read_dir(dev.join("hwmon"))
                .ok()?
                .flatten()
                .map(|e| e.path())
                .next();
            let (temp, power) = match &hwmon {
                Some(h) => (
                    num(&h.join("temp1_input")).map(|m| m as f32 / 1000.0),
                    num(&h.join("power1_average"))
                        .or_else(|| num(&h.join("power1_input")))
                        .map(|u| u as f32 / 1_000_000.0),
                ),
                None => (None, None),
            };
            Some(GpuStats {
                name: "AMD Radeon".to_string(),
                vendor: GpuVendor::Amd,
                usage_pct: usage.map(|u| u.min(100) as f32),
                mem_used: used,
                mem_total: total.filter(|t| *t > 0),
                temp_c: temp,
                power_w: power,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn reads_amdgpu_cards_only() {
        let d = tempfile::tempdir().unwrap();
        let w = |p: &str, v: &str| {
            let p = d.path().join(p);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, format!("{v}\n")).unwrap();
        };
        // An NVIDIA card (read through nvidia-smi instead) and an AMD iGPU.
        w("card1/device/vendor", "0x10de");
        w("card2/device/vendor", "0x1002");
        w("card2/device/gpu_busy_percent", "7");
        w("card2/device/mem_info_vram_used", "16670720");
        w("card2/device/mem_info_vram_total", "2147483648");
        w("card2/device/hwmon/hwmon8/temp1_input", "50000");
        w("card2/device/hwmon/hwmon8/power1_input", "112000");
        // A connector, not a card.
        w("card2-DP-1/status", "connected");
        let g = read_amd(d.path());
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].vendor, GpuVendor::Amd);
        assert_eq!(g[0].usage_pct, Some(7.0));
        assert_eq!(g[0].mem_used, Some(16670720));
        assert_eq!(g[0].mem_total, Some(2147483648));
        assert_eq!(g[0].temp_c, Some(50.0));
        assert_eq!(g[0].power_w, Some(0.112));
        assert!(read_amd(&d.path().join("missing")).is_empty());
    }
}
