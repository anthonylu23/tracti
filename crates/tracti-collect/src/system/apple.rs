//! Apple GPUs from `ioreg -r -d 1 -c IOAccelerator` (no privileges
//! needed). Each accelerator entry starts with `+-o` and carries a `"model"
//! = "Apple M3 Pro"` line and a `"PerformanceStatistics" = {…}` line, with
//! `"Device Utilization %"=22` and `"In use system memory"=1442070528`
//! (bytes of shared memory the GPU holds). The GPU has no dedicated memory
//! and no temperature of its own here (the SoC die sensors give the CPU's).

use tracti_model::{GpuStats, GpuVendor};

/// The integer after `"key"=` (or `"key" = `) in `text`.
fn int_after(text: &str, key: &str) -> Option<u64> {
    let quoted = format!("\"{key}\"");
    let rest = &text[text.find(&quoted)? + quoted.len()..];
    let rest = rest.trim_start().strip_prefix('=')?.trim_start();
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

fn string_after(text: &str, key: &str) -> Option<String> {
    let quoted = format!("\"{key}\"");
    let rest = &text[text.find(&quoted)? + quoted.len()..];
    let rest = rest.trim_start().strip_prefix('=')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    Some(rest[..rest.find('"')?].to_string())
}

pub fn parse_ioreg(out: &str) -> Vec<GpuStats> {
    out.split("+-o ")
        .filter(|entry| entry.contains("\"PerformanceStatistics\""))
        .map(|entry| {
            let model = string_after(entry, "model").unwrap_or_else(|| "Apple".to_string());
            GpuStats {
                name: format!("{model} GPU"),
                vendor: GpuVendor::Apple,
                usage_pct: int_after(entry, "Device Utilization %").map(|u| u.min(100) as f32),
                mem_used: int_after(entry, "In use system memory"),
                mem_total: None,
                temp_c: None,
                power_w: None,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_an_accelerator_entry() {
        let out = r#"+-o AGXAcceleratorG15X  <class AGXAcceleratorG15X, id 0x1000002, registered>
    {
      "IOClass" = "AGXAcceleratorG15X"
      "PerformanceStatistics" = {"In use system memory (driver)"=0,"Alloc system memory"=5329076224,"Tiler Utilization %"=22,"Renderer Utilization %"=21,"Device Utilization %"=23,"In use system memory"=1442070528}
      "model" = "Apple M3 Pro"
    }
"#;
        let g = parse_ioreg(out);
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].name, "Apple M3 Pro GPU");
        assert_eq!(g[0].usage_pct, Some(23.0));
        assert_eq!(g[0].mem_used, Some(1442070528));
        assert_eq!(g[0].mem_total, None);
        assert!(parse_ioreg("").is_empty());
    }
}
