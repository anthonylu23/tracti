//! The compute section of the Machines & compute view: how the TUI and the
//! desktop read a machine's resource sample (levels, staleness, labels,
//! sparkline series), so both agree.

use chrono::{DateTime, Duration, Utc};
use std::time::Duration as StdDuration;
use tracti_model::{LoadAvg, MachineSystem, SystemPoint, SystemSample};

/// How often a client reloads the compute section while it is shown.
pub const RELOAD_EVERY: StdDuration = StdDuration::from_secs(10);

/// The span the sparklines cover.
pub const HISTORY_SECS: i64 = 3600;

/// A sample older than this is shown as stale (a peer asleep or
/// unreachable, or no client sampling).
pub fn stale_after() -> Duration {
    Duration::minutes(2)
}

/// How worrying a reading is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Ok,
    /// 85 % (or 85 °C) and up.
    Warn,
    /// 95 % (or 95 °C) and up.
    Alert,
}

fn level(v: Option<f32>, warn: f32, alert: f32) -> Level {
    match v {
        Some(v) if v >= alert => Level::Alert,
        Some(v) if v >= warn => Level::Warn,
        _ => Level::Ok,
    }
}

/// A use share (CPU, memory, disk, VRAM, GPU).
pub fn pct_level(v: Option<f32>) -> Level {
    level(v, 85.0, 95.0)
}

pub fn temp_level(v: Option<f32>) -> Level {
    level(v, 85.0, 95.0)
}

/// `42%`, `–`.
pub fn pct(v: Option<f32>) -> String {
    v.map_or_else(|| "–".into(), |v| format!("{:.0}%", v.clamp(0.0, 100.0)))
}

/// `61°`, `–`.
pub fn temp(v: Option<f32>) -> String {
    v.map_or_else(|| "–".into(), |v| format!("{v:.0}°"))
}

/// Binary sizes, compact: `512M`, `11.2G`, `1.8T`.
pub fn bytes(n: u64) -> String {
    const K: f64 = 1024.0;
    let n = n as f64;
    if n < K * K * K {
        format!("{:.0}M", n / (K * K))
    } else if n < K * K * K * K {
        let g = n / (K * K * K);
        if g < 100.0 {
            format!("{g:.1}G")
        } else {
            format!("{g:.0}G")
        }
    } else {
        format!("{:.1}T", n / (K * K * K * K))
    }
}

/// `11.2/31.0G`: used over total, in the total's unit.
pub fn used_of(used: u64, total: u64) -> String {
    let t = bytes(total);
    let unit = t.chars().last().unwrap_or('G');
    let u = bytes(used);
    if u.ends_with(unit) {
        format!("{}/{t}", &u[..u.len() - 1])
    } else {
        format!("{u}/{t}")
    }
}

/// Load over 1 minute: `4.80`.
pub fn load(l: Option<LoadAvg>) -> String {
    l.map_or_else(|| "–".into(), |l| format!("{:.2}", l.one))
}

/// `3d 4h`, `5h 12m`, `40m`.
pub fn uptime(secs: Option<u64>) -> String {
    let Some(s) = secs else { return "–".into() };
    let (d, h, m) = (s / 86_400, s % 86_400 / 3600, s % 3600 / 60);
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else {
        format!("{m}m")
    }
}

/// Hardware names without vendor boilerplate: `AMD Ryzen 9 9950X3D
/// 16-Core Processor` → `Ryzen 9 9950X3D`, `NVIDIA GeForce RTX 5080` →
/// `RTX 5080`, `Intel(R) Core(TM) i7-1185G7 @ 3.00GHz` → `Core i7-1185G7`.
pub fn short_hw(name: &str) -> String {
    let mut s = name
        .replace("(R)", "")
        .replace("(TM)", "")
        .replace("(tm)", "");
    if let Some(i) = s.find(" @ ") {
        s.truncate(i);
    }
    let words: Vec<&str> = s
        .split_whitespace()
        .filter(|w| {
            !matches!(
                *w,
                "AMD" | "NVIDIA" | "GeForce" | "Intel" | "Processor" | "CPU" | "with"
            ) && !w.ends_with("-Core")
        })
        .collect();
    if words.is_empty() {
        name.trim().to_string()
    } else {
        words.join(" ")
    }
}

/// How current a machine's sample is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    /// Within [`stale_after`].
    Live,
    /// Older: shown muted, with its age.
    Stale(Duration),
    /// The machine never reported (its tracti predates resource samples).
    Missing,
}

pub fn freshness(m: &MachineSystem, now: DateTime<Utc>) -> Freshness {
    match &m.latest {
        None => Freshness::Missing,
        Some(s) if now - s.at > stale_after() => Freshness::Stale(now - s.at),
        Some(_) => Freshness::Live,
    }
}

/// The note for a machine without a current sample, if any: `as of 6m
/// ago`, `no data (update tracti there)`.
pub fn freshness_note(f: Freshness) -> Option<String> {
    match f {
        Freshness::Live => None,
        Freshness::Stale(d) => Some(format!("as of {} ago", crate::fmt::span(d))),
        Freshness::Missing => Some("no data (update tracti there)".into()),
    }
}

/// One series of the history, averaged into `width` equal time slots
/// ending at `now` and spanning [`HISTORY_SECS`]; a slot without points
/// is `None` (no client was sampling, or the peer was unreachable).
pub fn series(
    history: &[SystemPoint],
    value: impl Fn(&SystemPoint) -> Option<f32>,
    now: DateTime<Utc>,
    width: usize,
) -> Vec<Option<f32>> {
    if width == 0 {
        return Vec::new();
    }
    let span_ms = HISTORY_SECS * 1000;
    let start = now.timestamp_millis() - span_ms;
    let mut sum = vec![(0.0f64, 0u32); width];
    for p in history {
        let Some(v) = value(p) else { continue };
        let off = p.at.timestamp_millis() - start;
        if off < 0 || off > span_ms {
            continue;
        }
        let i = ((off as i128 * width as i128) / span_ms as i128).min(width as i128 - 1) as usize;
        sum[i].0 += v as f64;
        sum[i].1 += 1;
    }
    sum.into_iter()
        .map(|(s, n)| (n > 0).then(|| (s / n as f64) as f32))
        .collect()
}

/// A sparkline of percentages (0–100) in block characters; gaps are
/// spaces.
pub fn spark(values: &[Option<f32>]) -> String {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    values
        .iter()
        .map(|v| match v {
            None => ' ',
            Some(v) => {
                let i = ((v.clamp(0.0, 100.0) / 100.0) * 7.0).round() as usize;
                BARS[i.min(7)]
            }
        })
        .collect()
}

/// The worst level across a sample's readings (for a machine's dot).
pub fn worst(s: &SystemSample) -> Level {
    let mut l = pct_level(s.cpu.usage_pct)
        .max(pct_level(s.memory.pct()))
        .max(temp_level(s.cpu.temp_c))
        .max(pct_level(s.disk.as_ref().and_then(|d| d.pct())));
    for g in &s.gpus {
        l = l.max(temp_level(g.temp_c)).max(pct_level(g.mem_pct()));
    }
    l
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracti_model::{CpuStats, MemStats};

    #[test]
    fn levels_and_labels() {
        assert_eq!(pct_level(Some(84.9)), Level::Ok);
        assert_eq!(pct_level(Some(85.0)), Level::Warn);
        assert_eq!(pct_level(Some(97.0)), Level::Alert);
        assert_eq!(temp_level(None), Level::Ok);
        assert_eq!(pct(Some(41.6)), "42%");
        assert_eq!(temp(Some(61.4)), "61°");
        assert_eq!(bytes(512 * 1024 * 1024), "512M");
        assert_eq!(bytes(11_590_000_000), "10.8G");
        assert_eq!(
            used_of(11_590_000_000, 32 * 1024 * 1024 * 1024),
            "10.8/32.0G"
        );
        assert_eq!(
            used_of(512 * 1024 * 1024, 16 * 1024 * 1024 * 1024),
            "512M/16.0G"
        );
        assert_eq!(uptime(Some(3 * 86_400 + 4 * 3600 + 5)), "3d 4h");
        assert_eq!(uptime(Some(5 * 3600 + 12 * 60)), "5h 12m");
        assert_eq!(
            short_hw("AMD Ryzen 9 9950X3D 16-Core Processor"),
            "Ryzen 9 9950X3D"
        );
        assert_eq!(short_hw("NVIDIA GeForce RTX 5080"), "RTX 5080");
        assert_eq!(short_hw("Apple M3 Pro"), "Apple M3 Pro");
        assert_eq!(
            short_hw("11th Gen Intel(R) Core(TM) i7-1185G7 @ 3.00GHz"),
            "11th Gen Core i7-1185G7"
        );
    }

    fn machine(at: Option<DateTime<Utc>>) -> MachineSystem {
        MachineSystem {
            machine: "m".into(),
            latest: at.map(|at| SystemSample {
                at,
                cpu: CpuStats::default(),
                memory: MemStats::default(),
                disk: None,
                gpus: vec![],
                uptime_secs: None,
            }),
            history: vec![],
        }
    }

    #[test]
    fn freshness_of_samples() {
        let now = Utc::now();
        assert_eq!(freshness(&machine(Some(now)), now), Freshness::Live);
        let f = freshness(&machine(Some(now - Duration::minutes(6))), now);
        assert_eq!(freshness_note(f).unwrap(), "as of 6m ago");
        assert_eq!(freshness(&machine(None), now), Freshness::Missing);
    }

    #[test]
    fn series_averages_slots_and_keeps_gaps() {
        let now = Utc::now();
        let p = |mins_ago: i64, v: f32| SystemPoint {
            at: now - Duration::minutes(mins_ago),
            cpu_pct: Some(v),
            mem_pct: None,
            gpu_pct: None,
            cpu_temp_c: None,
            gpu_temp_c: None,
        };
        // 4 slots of 15 minutes: two points in the last one, none in the
        // second, one too old to show.
        let h = [p(90, 99.0), p(50, 10.0), p(5, 40.0), p(1, 60.0)];
        let s = series(&h, |p| p.cpu_pct, now, 4);
        assert_eq!(s, [Some(10.0), None, None, Some(50.0)]);
        assert_eq!(spark(&s), "▂  ▅");
        assert_eq!(spark(&[Some(0.0), Some(100.0)]), "▁█");
    }
}
