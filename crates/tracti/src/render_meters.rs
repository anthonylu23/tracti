//! Rendering of meter history (`tracti meters --history`) and pace forecasts
//! (`tracti forecast`).

use crate::fmt;
use crate::render::{right, table};
use chrono::{DateTime, Local, Utc};
use tracti_model::{ForecastBasis, MeterSeries, WindowForecast, WindowKind};

/// Window instances listed per series; older ones are summarized.
const MAX_PERIODS: usize = 20;
/// Width of a period's sparkline.
const TREND_WIDTH: usize = 24;

pub(crate) fn window_label(
    provider: tracti_model::Provider,
    kind: WindowKind,
    minutes: u64,
    scope: &str,
) -> String {
    let base = match kind {
        WindowKind::FiveHour => "5 hours".to_string(),
        WindowKind::Weekly => "weekly".to_string(),
        WindowKind::Other => format!("{minutes} min"),
    };
    if let Some(pool) = tracti_model::QuotaPool::for_meter(provider, scope)
        && pool != tracti_model::QuotaPool::Plan
    {
        return format!("{} {base}", pool.label());
    }
    match scope.split_once(':') {
        // A limit of its own: a model's (`weekly Fable`) or a group of
        // models' (Antigravity's Claude and GPT models: `weekly 3p`).
        Some(("model" | "group", m)) => format!("{base} {m}"),
        Some((_, s)) => format!("{base} ({s})"),
        None if scope.is_empty() => base,
        None => format!("{base} {scope}"),
    }
}

fn account(a: Option<&str>) -> String {
    a.map(fmt::short_id).unwrap_or_default()
}

/// A local time: weekday and time within the coming/past six days, else
/// the date.
fn when(t: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let l = t.with_timezone(&Local);
    if (t - now).num_days().abs() < 6 {
        l.format("%a %H:%M").to_string()
    } else {
        l.format("%m-%d %H:%M").to_string()
    }
}

/// Percentages as a sparkline on a fixed 0–100 scale, at most `width`
/// wide (each cell shows the peak of the readings it covers).
fn sparkline(values: &[f64], width: usize) -> String {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    if values.is_empty() || width == 0 {
        return String::new();
    }
    let cells = values.len().min(width);
    (0..cells)
        .map(|c| {
            let lo = c * values.len() / cells;
            let hi = ((c + 1) * values.len() / cells).max(lo + 1);
            let peak = values[lo..hi].iter().copied().fold(f64::MIN, f64::max);
            BARS[((peak.clamp(0.0, 100.0) / 100.0) * 7.0).round() as usize]
        })
        .collect()
}

fn pct(v: f64) -> String {
    format!("{v:.0}%")
}

pub fn history(series: &[MeterSeries]) {
    if series.is_empty() {
        println!("no plan readings in this range");
        return;
    }
    let now = Utc::now();
    for (n, s) in series.iter().enumerate() {
        if n > 0 {
            println!();
        }
        let (Some(first), Some(last)) = (s.points.first(), s.points.last()) else {
            continue;
        };
        println!(
            "{} {}{} · {} · {} readings, {} → {}",
            s.provider,
            account(s.account_id.as_deref()),
            s.plan
                .as_deref()
                .map(|p| format!(" {p}"))
                .unwrap_or_default(),
            window_label(s.provider, s.window, s.window_minutes, &s.scope),
            s.points.len(),
            fmt::local(first.observed_at, true),
            fmt::local(last.observed_at, true),
        );
        let mut tab = table(&[
            "window",
            "readings",
            "last seen",
            "peak",
            "last",
            "trend",
            "",
        ]);
        let skipped = s.periods.len().saturating_sub(MAX_PERIODS);
        for p in &s.periods[skipped..] {
            let span = match (p.start, p.resets_at) {
                (Some(a), Some(b)) => {
                    let (a, b) = (a.with_timezone(&Local), b.with_timezone(&Local));
                    let end = if a.date_naive() == b.date_naive() {
                        b.format("%H:%M")
                    } else {
                        b.format("%a %m-%d %H:%M")
                    };
                    format!("{} → {end}", a.format("%a %m-%d %H:%M"))
                }
                _ => "(no reset time)".to_string(),
            };
            let values: Vec<f64> = s
                .points
                .iter()
                .filter(|x| {
                    x.observed_at >= p.first_observed
                        && x.observed_at <= p.last_observed
                        && match (x.resets_at, p.resets_at) {
                            (Some(a), Some(b)) => {
                                (a - b).num_seconds().abs() <= tracti_model::RESET_TOLERANCE_SECS
                            }
                            _ => true,
                        }
                })
                .map(|x| x.used_percent)
                .collect();
            let note = match p.superseded_at {
                Some(t) => format!("replaced {}", when(t, now)),
                None if p.resets_at.is_some_and(|r| r > now) => "current".into(),
                None => String::new(),
            };
            tab.add_row(vec![
                match s
                    .points
                    .iter()
                    .find(|x| x.observed_at == p.first_observed)
                    .and_then(|x| x.plan.as_deref())
                {
                    Some(plan) => format!("{plan}  {span}"),
                    None => span,
                },
                p.readings.to_string(),
                fmt::local(p.last_observed, true),
                pct(p.peak_percent),
                pct(p.last_percent),
                sparkline(&values, TREND_WIDTH),
                note,
            ]);
        }
        right(&mut tab, 1);
        if let Some(c) = tab.column_mut(5) {
            c.set_cell_alignment(comfy_table::CellAlignment::Left);
        }
        if let Some(c) = tab.column_mut(6) {
            c.set_cell_alignment(comfy_table::CellAlignment::Left);
        }
        println!("{tab}");
        if skipped > 0 {
            println!("  … {skipped} earlier windows not shown (narrow the range with --since)");
        }
    }
}

fn rate(f: &WindowForecast) -> String {
    let Some(r) = f.rate_percent_per_hour else {
        return "–".into();
    };
    let (v, unit) = if f.window == WindowKind::Weekly {
        (r * 24.0, "%/day")
    } else {
        (r, "%/h")
    };
    if v < 10.0 {
        format!("{v:.1}{unit}")
    } else {
        format!("{v:.0}{unit}")
    }
}

pub fn forecast(fs: &[WindowForecast]) {
    let now = Utc::now();
    let mut tab = table(&[
        "provider", "account", "window", "used", "pace", "rate", "at reset", "runs out", "resets",
        "seen", "basis",
    ]);
    let mut unconfirmed = false;
    for f in fs {
        let dash = || "–".to_string();
        let runs_out = match f.runs_out_at {
            Some(t) if t <= f.observed_at => format!("out since {}", when(t, now)),
            Some(t) if t <= now => {
                unconfirmed = true;
                format!("{}?", when(t, now))
            }
            Some(t) => when(t, now),
            None => dash(),
        };
        let basis = if f.stale {
            "stale"
        } else {
            match f.basis {
                ForecastBasis::Readings => "trend",
                ForecastBasis::WindowAverage => "average",
                ForecastBasis::Insufficient => "–",
            }
        };
        tab.add_row(vec![
            f.provider.to_string(),
            account(f.account_id.as_deref()),
            window_label(f.provider, f.window, f.window_minutes, &f.scope),
            if f.stale {
                format!("({})", pct(f.used_percent))
            } else {
                pct(f.used_percent)
            },
            f.pace.map_or_else(dash, |p| format!("{p:.1}×")),
            rate(f),
            f.projected_at_reset.map_or_else(dash, pct),
            runs_out,
            fmt::until(f.resets_at, now),
            fmt::ago(Some(f.observed_at), now),
            basis.into(),
        ]);
    }
    right(&mut tab, 3);
    if let Some(c) = tab.column_mut(10) {
        c.set_cell_alignment(comfy_table::CellAlignment::Left);
    }
    println!("{tab}");
    if fs.is_empty() {
        println!("no plan readings yet");
        return;
    }
    println!(
        "pace: share used over share of the window elapsed (1.0× = even pace); rate: trend of recent readings, or the window average"
    );
    if fs.iter().any(|f| f.stale) {
        println!(
            "(n%): the window reset after its last reading, so current use is unknown until the tool is used again"
        );
    }
    if unconfirmed {
        println!(
            "time?: projected from a reading older than that time; no reading since confirms it"
        );
    }
}

fn date(t: DateTime<Utc>) -> String {
    t.with_timezone(&Local).format("%a %m-%d %H:%M").to_string()
}

fn span(d: chrono::Duration) -> String {
    if d.num_hours() < 1 {
        format!("{}m", d.num_minutes())
    } else if d.num_hours() < 48 {
        format!("{}h {}m", d.num_hours(), d.num_minutes() % 60)
    } else {
        format!("{}d {}h", d.num_days(), d.num_hours() % 24)
    }
}

/// `tracti resets`: the next reset of every plan window, by provider, then the
/// windows that reset early in the range.
pub fn resets(
    r: &tracti_model::Resets,
    providers: &[tracti_model::Provider],
    since: Option<DateTime<Utc>>,
) {
    use tracti_model::ResetState;
    let now = Utc::now();
    let mut tab = table(&[
        "provider", "account", "plan", "window", "used", "resets", "", "seen",
    ]);
    for u in &r.upcoming {
        let (at, until) = match u.state {
            ResetState::Scheduled => (
                u.resets_at.map(|t| when(t, now)).unwrap_or_default(),
                fmt::until(u.resets_at, now),
            ),
            ResetState::Passed => (
                u.resets_at.map(|t| when(t, now)).unwrap_or_default(),
                "reset (no reading since)".into(),
            ),
            ResetState::NotStarted => (
                "not started".into(),
                format!(
                    "{} after next use",
                    span(chrono::Duration::minutes(u.window_minutes as i64))
                ),
            ),
            ResetState::Unknown => ("–".into(), "unknown".into()),
        };
        tab.add_row(vec![
            u.provider.to_string(),
            account(u.account_id.as_deref()),
            u.plan.clone().unwrap_or_default(),
            window_label(u.provider, u.window, u.window_minutes, &u.scope),
            pct(u.used_percent),
            at,
            until,
            fmt::ago(Some(u.observed_at), now),
        ]);
    }
    right(&mut tab, 4);
    if r.upcoming.is_empty() {
        println!("no plan readings");
    } else {
        println!("{tab}");
    }
    for p in providers {
        if !r.upcoming.iter().any(|u| u.provider == *p) {
            let why = match p {
                tracti_model::Provider::Antigravity => " (nothing on disk names its plan)",
                _ => "",
            };
            println!("{p}: no plan readings{why}");
        }
    }

    println!();
    let range = since.map_or_else(
        || "ever".to_string(),
        |t| format!("since {}", fmt::local(t, false)),
    );
    if r.unscheduled.is_empty() {
        println!("no unscheduled resets {range}");
        return;
    }
    println!("unscheduled resets {range} (a window replaced before its reset time):");
    let mut tab = table(&[
        "reset by", "provider", "account", "window", "before", "after", "was due", "early by",
    ]);
    for u in &r.unscheduled {
        tab.add_row(vec![
            date(u.reset_by),
            u.provider.to_string(),
            account(u.account_id.as_deref()),
            window_label(u.provider, u.window, u.window_minutes, &u.scope),
            pct(u.before_percent),
            pct(u.after_percent),
            date(u.scheduled_at),
            span(u.scheduled_at - u.reset_by),
        ]);
    }
    right(&mut tab, 4);
    right(&mut tab, 5);
    println!("{tab}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparklines_and_labels() {
        assert_eq!(sparkline(&[0.0, 50.0, 100.0], 10), "▁▅█");
        assert_eq!(sparkline(&[0.0, 100.0, 0.0, 0.0], 2), "█▁");
        assert_eq!(sparkline(&[], 5), "");
        assert_eq!(
            window_label(
                tracti_model::Provider::Claude,
                WindowKind::Weekly,
                10080,
                "model:opus"
            ),
            "weekly opus"
        );
        assert_eq!(
            window_label(
                tracti_model::Provider::Claude,
                WindowKind::FiveHour,
                300,
                ""
            ),
            "5 hours"
        );
        assert_eq!(
            window_label(
                tracti_model::Provider::Antigravity,
                WindowKind::FiveHour,
                300,
                ""
            ),
            "Gemini 5 hours"
        );
        assert_eq!(
            window_label(
                tracti_model::Provider::Antigravity,
                WindowKind::Weekly,
                10080,
                "group:3p"
            ),
            "Claude/GPT weekly"
        );
        assert_eq!(
            window_label(
                tracti_model::Provider::Claude,
                WindowKind::Weekly,
                10080,
                "surface:chat"
            ),
            "weekly (chat)"
        );
    }
}
