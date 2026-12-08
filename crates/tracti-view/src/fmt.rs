//! Human formatting, matching the CLI (`crates/tracti/src/fmt.rs`): compact
//! token counts, `$1,234` costs with a `~` prefix when estimated, relative
//! times.

use chrono::{DateTime, Local, Utc};
use tracti_model::{Bucket, Confidence, Cost, PlanShare};

pub fn tokens(n: u64) -> String {
    let f = n as f64;
    if n >= 1_000_000_000 {
        format!("{:.2}B", f / 1e9)
    } else if n >= 1_000_000 {
        format!("{:.1}M", f / 1e6)
    } else if n >= 10_000 {
        format!("{:.0}K", f / 1e3)
    } else if n >= 1_000 {
        format!("{:.1}K", f / 1e3)
    } else {
        n.to_string()
    }
}

pub fn usd(v: f64) -> String {
    if v == 0.0 {
        "$0".into()
    } else if v < 0.01 {
        "<$0.01".into()
    } else if v < 1000.0 {
        format!("${v:.2}")
    } else {
        format!("${}", group_thousands(v.round() as u64))
    }
}

/// A cost, prefixed with `~` when any part of it is an estimate.
pub fn cost(c: &Cost) -> String {
    if c.estimated {
        format!("~{}", usd(c.total()))
    } else {
        usd(c.total())
    }
}

/// A cost, with a trailing `*` when some requests had no price.
pub fn cost_flagged(c: &Cost, unpriced: u64) -> String {
    if unpriced > 0 {
        format!("{}*", cost(c))
    } else {
        cost(c)
    }
}

/// Cost with cents always shown (headline totals), e.g. `$1,234.56`.
pub fn cost_exact(c: &Cost) -> String {
    let v = c.total();
    let whole = v.trunc() as u64;
    let cents = ((v - v.trunc()) * 100.0).round() as u64;
    let (whole, cents) = if cents == 100 {
        (whole + 1, 0)
    } else {
        (whole, cents)
    };
    let s = format!("${}.{cents:02}", group_thousands(whole));
    if c.estimated { format!("~{s}") } else { s }
}

pub fn group_thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub fn pct(v: Option<f64>) -> String {
    v.map_or_else(|| "–".into(), |r| format!("{:.0}%", r * 100.0))
}

/// Compact duration: `45s`, `12m`, `3h`, `2d`.
pub fn span(d: chrono::Duration) -> String {
    let s = d.num_seconds().max(0);
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else if s < 172_800 {
        format!("{}h", s / 3600)
    } else {
        format!("{}d", s / 86_400)
    }
}

pub fn ago(t: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
    let Some(t) = t else { return "–".into() };
    let d = now - t;
    if d.num_seconds() < 60 {
        "just now".into()
    } else {
        format!("{} ago", span(d))
    }
}

/// Compact age for dense lists: `now`, `4m`, `19h`, `2d`.
pub fn ago_short(t: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
    let Some(t) = t else { return "–".into() };
    let d = now - t;
    if d.num_seconds() < 60 {
        "now".into()
    } else {
        span(d)
    }
}

/// Time left, compact: `45m`, `2h 10m`, `3d 4h`; `now` once passed.
pub fn left(t: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let d = t - now;
    if d.num_seconds() <= 0 {
        "now".into()
    } else if d.num_minutes() < 60 {
        format!("{}m", d.num_minutes().max(1))
    } else if d.num_hours() < 48 {
        format!("{}h {:02}m", d.num_hours(), d.num_minutes() % 60)
    } else {
        format!("{}d {}h", d.num_days(), d.num_hours() % 24)
    }
}

pub fn until(t: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
    let Some(t) = t else { return "–".into() };
    let d = t - now;
    if d.num_seconds() <= 0 {
        "reset".into()
    } else if d.num_minutes() < 60 {
        format!("in {}m", d.num_minutes())
    } else if d.num_hours() < 48 {
        format!("in {}h {}m", d.num_hours(), d.num_minutes() % 60)
    } else {
        format!("in {}d {}h", d.num_days(), d.num_hours() % 24)
    }
}

pub fn local(t: DateTime<Utc>, with_time: bool) -> String {
    let l = t.with_timezone(&Local);
    if with_time {
        l.format("%Y-%m-%d %H:%M").to_string()
    } else {
        l.format("%Y-%m-%d").to_string()
    }
}

/// A bucket start in the local time zone, at the bucket's resolution.
pub fn period(t: DateTime<Utc>, bucket: Option<Bucket>) -> String {
    let l = t.with_timezone(&Local);
    match bucket {
        Some(Bucket::Hour) => l.format("%m-%d %H:00").to_string(),
        Some(Bucket::Week) => l.format("wk %m-%d").to_string(),
        _ => l.format("%a %m-%d").to_string(),
    }
}

pub fn short_id(id: &str) -> String {
    match id.split_once('/') {
        Some((head, tail)) => format!("{}…/{tail}", head.chars().take(8).collect::<String>()),
        None if id.chars().count() > 13 => format!("{}…", id.chars().take(12).collect::<String>()),
        None => id.to_string(),
    }
}

/// At most `n` characters, with `…` when cut.
pub fn trunc(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else if n == 0 {
        String::new()
    } else {
        let mut out: String = s.chars().take(n - 1).collect();
        out.push('…');
        out
    }
}

/// First line of a title, whitespace collapsed.
pub fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `plan 42% wk`: an account's plan use over the range, if measured.
pub fn plan_use(p: Option<&PlanShare>) -> Option<String> {
    let p = p?;
    let used = p.used_percent?;
    let window = if p.window_minutes == 300 { "5h" } else { "wk" };
    let spans = if p.windows > 1 {
        format!(" over {} windows", p.windows)
    } else {
        String::new()
    };
    Some(format!("plan {used:.0}% {window}{spans}"))
}

/// The label of a misc row: `misc ~26% (17–40%) high`, or why it is unknown.
pub fn misc_label(p: Option<&PlanShare>) -> String {
    let Some(p) = p else {
        return "misc  unknown".into();
    };
    if p.used_percent.is_none() {
        return "misc  unknown (no plan readings)".into();
    }
    let Some(m) = p.misc_percent else {
        return "misc  unknown (no calibration)".into();
    };
    let band = match (p.misc_low, p.misc_high) {
        (Some(l), Some(h)) if (h - l).abs() >= 0.5 => format!(" ({l:.0}–{h:.0}%)"),
        _ => String::new(),
    };
    let conf = match p.confidence {
        Some(Confidence::High) => " high",
        Some(Confidence::Medium) => " medium",
        Some(Confidence::Low) => " low",
        _ => "",
    };
    format!("misc (est.)  {m:.0}%{band}{conf}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!(tokens(999), "999");
        assert_eq!(tokens(1_500), "1.5K");
        assert_eq!(tokens(340_000), "340K");
        assert_eq!(tokens(2_500_000), "2.5M");
        assert_eq!(usd(0.0), "$0");
        assert_eq!(usd(0.004), "<$0.01");
        assert_eq!(usd(12.345), "$12.35");
        assert_eq!(usd(12_345.6), "$12,346");
        let c = Cost {
            output: 1234.567,
            ..Default::default()
        };
        assert_eq!(cost_exact(&c), "$1,234.57");
        let est = Cost {
            estimated: true,
            ..c
        };
        assert_eq!(cost(&est), "~$1,235");
        assert_eq!(cost_exact(&est), "~$1,234.57");
        assert_eq!(cost_flagged(&c, 2), "$1,235*");
        assert_eq!(trunc("abcdef", 4), "abc…");
        assert_eq!(trunc("abc", 4), "abc");
        assert_eq!(span(chrono::Duration::seconds(90)), "1m");
        assert_eq!(short_id("0123456789abcdef"), "0123456789ab…");
    }
}
