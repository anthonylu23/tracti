//! Rendering of the misc estimate (`tracti misc`).

use crate::fmt;
use crate::render::{right, table};
use chrono::Utc;
use tracti_model::{Calibration, Confidence, MiscEstimate, WindowKind};

/// Plan percentage points: one decimal below 10.
fn pts(v: f64) -> String {
    if v.abs() < 10.0 {
        format!("{v:.1}%")
    } else {
        format!("{v:.0}%")
    }
}

fn window(minutes: u64) -> String {
    match WindowKind::from_minutes(minutes) {
        WindowKind::FiveHour => "5 hours".into(),
        WindowKind::Weekly => "weekly".into(),
        WindowKind::Other => format!("{minutes} min"),
    }
}

fn confidence(c: Confidence) -> &'static str {
    match c {
        Confidence::None => "none",
        Confidence::Low => "low",
        Confidence::Medium => "medium",
        Confidence::High => "high",
    }
}

fn calibration(c: &Calibration) -> String {
    let target = match c.scope.as_str() {
        "" if c.provider == tracti_model::Provider::Antigravity => "Gemini meter".into(),
        "group:3p" => "Claude/GPT meter".into(),
        "" => "plan-wide meter".to_string(),
        s => s.strip_prefix("surface:").unwrap_or(s).replace('_', " ") + " share",
    };
    format!(
        "{} {} {}: {:.2} %/$ ({:.2}–{:.2}) from {} intervals in {} window{}, fitted on the {target}",
        c.provider,
        fmt::short_id(&c.account_id),
        window(c.window_minutes),
        c.percent_per_usd,
        c.low,
        c.high,
        c.samples,
        c.windows,
        if c.windows == 1 { "" } else { "s" },
    )
}

pub fn misc(m: &[MiscEstimate]) {
    let now = Utc::now();
    let mut tab = table(&[
        "provider",
        "account",
        "window",
        "resets",
        "used",
        "local cost",
        "explained",
        "misc",
        "range",
        "confidence",
    ]);
    let mut prev = None;
    for e in m {
        // Estimates come newest first per account and window; an older one
        // whose reset time is still ahead was reset early.
        let key = (
            e.provider,
            e.account_id.as_str(),
            e.window_minutes,
            &e.scope,
        );
        let newest = prev != Some(key);
        prev = Some(key);
        let resets = match e.resets_at {
            Some(r) if r <= now => format!("ended {}", fmt::local(r, true)),
            Some(_) if !newest => "reset early".into(),
            r => fmt::until(r, now),
        };
        let misc = match (e.misc_percent, e.misc_low) {
            (Some(v), _) => pts(v),
            (None, Some(lo)) => format!("≥{}", pts(lo)),
            (None, None) => "–".into(),
        };
        let range = match (e.misc_percent, e.misc_low, e.misc_high) {
            (Some(_), Some(lo), Some(hi)) => format!("{}–{}", pts(lo), pts(hi)),
            _ => "–".into(),
        };
        tab.add_row(vec![
            e.provider.to_string(),
            fmt::short_id(&e.account_id),
            crate::render_meters::window_label(
                e.provider,
                WindowKind::from_minutes(e.window_minutes),
                e.window_minutes,
                &e.scope,
            ),
            resets,
            pts(e.used_percent),
            fmt::usd(e.local_cost_usd),
            e.explained_percent.map_or_else(|| "–".into(), pts),
            misc,
            range,
            confidence(e.confidence).into(),
        ]);
    }
    right(&mut tab, 4);
    println!("{tab}");
    if m.is_empty() {
        println!("Misc needs plan readings from Codex, Claude or Antigravity.");
        return;
    }

    // Surface split (Claude weekly): chat/cowork/other are misc by
    // definition; Claude Code beyond local usage is untracked Claude Code.
    for e in m.iter().filter(|e| !e.surfaces.is_empty()) {
        let parts: Vec<String> = e
            .surfaces
            .iter()
            .map(|s| {
                let extra = match (s.surface.as_str(), e.untracked_code_percent) {
                    ("claude_code", Some(u)) => format!(" (untracked {})", pts(u)),
                    _ => String::new(),
                };
                format!("{} {}{extra}", s.surface.replace('_', " "), pts(s.percent))
            })
            .collect();
        let when = e
            .resets_at
            .map(|r| format!(" (resets {})", fmt::local(r, true)))
            .unwrap_or_default();
        println!(
            "{} {} {}{when}: {}",
            e.provider,
            fmt::short_id(&e.account_id),
            window(e.window_minutes),
            parts.join(", ")
        );
    }

    let mut seen = Vec::new();
    let mut missing = false;
    for e in m {
        match &e.calibration {
            Some(c) => {
                let key = (
                    c.provider,
                    c.account_id.clone(),
                    c.window_minutes,
                    c.scope.clone(),
                );
                if !seen.contains(&key) {
                    seen.push(key);
                    println!("{}", calibration(c));
                }
            }
            None if !e.incomplete => missing = true,
            None => {}
        }
    }
    if m.iter().any(|e| e.incomplete) {
        println!(
            "Unidentified or unpriced requests make the affected local costs partial and misc unknown."
        );
    }
    if missing {
        println!(
            "no calibration yet where misc is –: it needs at least 3 stretches in which the meter rose \
             5 points (2 for 0.1 % readings) alongside local usage, within the last 4 weeks (8 for weekly windows)"
        );
    }
    let mut prev = None;
    if m.iter().any(|e| {
        let key = Some((
            e.provider,
            e.account_id.as_str(),
            e.window_minutes,
            &e.scope,
        ));
        let newest = prev != key;
        prev = key;
        newest
            && e.resets_at.is_some_and(|r| r > now)
            && e.observed_at
                .is_some_and(|o| now - o > chrono::Duration::minutes(e.window_minutes as i64 / 4))
    }) {
        println!(
            "some current windows have old readings; misc covers usage up to the latest reading"
        );
    }
}
