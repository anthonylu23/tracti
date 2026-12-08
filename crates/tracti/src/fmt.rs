//! Human formatting helpers.

use chrono::{DateTime, Local, Utc};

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
pub fn cost(c: &tracti_model::Cost) -> String {
    if c.estimated {
        format!("~{}", usd(c.total()))
    } else {
        usd(c.total())
    }
}

fn group_thousands(n: u64) -> String {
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

pub fn ago(t: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
    let Some(t) = t else { return "–".into() };
    let d = now - t;
    if d.num_seconds() < 60 {
        "just now".into()
    } else if d.num_minutes() < 60 {
        format!("{}m ago", d.num_minutes())
    } else if d.num_hours() < 48 {
        format!("{}h ago", d.num_hours())
    } else {
        format!("{}d ago", d.num_days())
    }
}

pub fn until(t: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
    let Some(t) = t else { return "–".into() };
    let d = t - now;
    if d.num_seconds() <= 0 {
        "passed".into()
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

pub fn short_id(id: &str) -> String {
    match id.split_once('/') {
        Some((head, tail)) => format!("{}…/{tail}", head.chars().take(8).collect::<String>()),
        None if id.chars().count() > 13 => format!("{}…", id.chars().take(12).collect::<String>()),
        None => id.to_string(),
    }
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
        assert_eq!(short_id("0123456789abcdef"), "0123456789ab…");
        assert_eq!(short_id("0123456789abcdef/agent-x"), "01234567…/agent-x");
    }
}
