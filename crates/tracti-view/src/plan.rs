//! Plan usage as every client shows it: one card per account, one row
//! per plan window, with the tone, pace and tail docs/dev/ui.md specifies
//! ("Meter", "Account card"). Plain data; each client draws it its own way.

use crate::fmt;
use crate::worker::PlanData;
use chrono::{DateTime, Local, Utc};
use std::collections::BTreeMap;
use tracti_model::{
    Account, Dim, ForecastBasis, Limit, Provider, QuotaPool, ResetState, Resets, UsageRow,
    WindowForecast, WindowKind,
};

/// Grouping key for usage with no identified account.
pub const UNKNOWN_ACCOUNT: &str = "unknown";

/// Tone of a mark: the accent, or a warning/danger color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Normal,
    Warn,
    Danger,
    /// No current data (a window that reset without a new reading, or an
    /// idle one).
    Faint,
}

/// One account's plan usage.
#[derive(Debug, Clone, PartialEq)]
pub struct Card {
    pub provider: Provider,
    pub account_id: Option<String>,
    /// The config label, else the provider.
    pub name: String,
    pub plan: Option<String>,
    pub change: Option<String>,
    /// A short account id, only when a provider has several unlabeled logins.
    pub short_id: Option<String>,
    /// API-equivalent cost in range.
    pub cost: Option<String>,
    /// False for usage without meters (Antigravity): a one-line card.
    pub metered: bool,
    pub windows: Vec<WindowRow>,
    /// Early (unscheduled) resets in range, per window.
    pub early: Vec<EarlyReset>,
}

/// One plan window inside a card.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowRow {
    /// `5h`, `weekly`, or a model-scoped limit's model (`Fable`).
    pub label: String,
    /// Percent used, for the meter's fill (0 when stale).
    pub used: f64,
    /// The meter's tone.
    pub tone: Tone,
    /// `91%`, `0%` (idle) or `–` (stale).
    pub pct: String,
    /// `Faint`: muted; `Normal`: strong; else the tone, bold.
    pub pct_tone: Tone,
    /// `1.5× pace` and whether it is ahead of pace (warn); absent when
    /// idle, reset or unknown.
    pub pace: Option<(String, bool)>,
    /// `↻ 2h 10m` (faint), `out Tue 07:23` (danger), `not started` (faint).
    pub tail: (String, Tone),
    /// Not started: the window opens at the next use (clients may fold it).
    pub idle: bool,
}

/// `weekly 3× +62%`: a window's early resets and the use they gave back.
#[derive(Debug, Clone, PartialEq)]
pub struct EarlyReset {
    pub label: String,
    pub count: usize,
    /// `+62%`.
    pub back: String,
}

/// Forecasts grouped by account, in API order, then the accounts with
/// usage in range but no meters. `by_account` is usage keyed by provider
/// and account.
pub fn cards(
    p: &PlanData,
    by_account: &[UsageRow],
    accounts: &[Account],
    now: DateTime<Utc>,
) -> Vec<Card> {
    let forecasts: Vec<&WindowForecast> = p.forecasts.iter().collect();
    let mut keys: Vec<(Provider, Option<String>)> = Vec::new();
    for f in &forecasts {
        let k = (f.provider, f.account_id.clone());
        if !keys.contains(&k) {
            keys.push(k);
        }
    }
    let metered = keys.len();
    for r in by_account {
        let Some(provider) = r.key.get(&Dim::Provider).and_then(|v| v.parse().ok()) else {
            continue;
        };
        let account = r
            .key
            .get(&Dim::Account)
            .filter(|a| !a.is_empty())
            .and_then(|a| tracti_model::ids::account_id(a))
            .map(str::to_owned);
        let k = (provider, account);
        if r.cost.total() > 0.0 && !keys.contains(&k) {
            keys.push(k);
        }
    }
    keys.iter()
        .enumerate()
        .map(|(i, (provider, account_id))| {
            let mut windows: Vec<&WindowForecast> = forecasts
                .iter()
                .copied()
                .filter(|f| f.provider == *provider && f.account_id == *account_id)
                .collect();
            // The plan's own windows first, then scoped ones (a model's, a
            // group's), each in API order: Antigravity's Gemini 5h and
            // weekly, then its Claude/GPT pair.
            windows.sort_by_key(|f| !f.scope.is_empty());
            let account = account_id.as_deref().and_then(|id| {
                accounts
                    .iter()
                    .find(|a| a.provider == *provider && a.account_id == id)
            });
            // Window order is for display. A shorter idle window can carry
            // a plan label from months before the latest weekly reading.
            let plan = account.and_then(|a| a.plan.clone()).or_else(|| {
                windows
                    .iter()
                    .filter(|f| f.plan.is_some())
                    .max_by_key(|f| f.observed_at)
                    .and_then(|f| f.plan.clone())
            });
            let siblings = keys.iter().filter(|(p, _)| p == provider).count();
            // Several logins of one provider without labels: tell them apart.
            let short_id = (siblings > 1 && account.is_none_or(|a| a.label.is_none()))
                .then(|| account_id.as_ref().map(|id| id.chars().take(6).collect()))
                .flatten();
            let cost = crate::usage::account_row(by_account, *provider, account_id.as_deref())
                .map(|r| fmt::cost(&r.cost));
            Card {
                provider: *provider,
                account_id: account_id.clone(),
                name: account
                    .and_then(|a| a.label.clone())
                    .unwrap_or_else(|| provider.to_string()),
                plan,
                change: account.and_then(|a| recent_change(a, now)),
                short_id,
                cost,
                metered: i < metered,
                windows: windows.iter().map(|f| window_row(f, p, now)).collect(),
                early: early_resets(&p.resets, *provider, account_id.as_deref()),
            }
        })
        .collect()
}

fn recent_change(account: &Account, now: DateTime<Utc>) -> Option<String> {
    let [.., old, new] = &account.plan_history[..] else {
        return None;
    };
    let age = now - new.since;
    (age >= chrono::Duration::zero() && age < chrono::Duration::hours(24))
        .then(|| format!("from {} · {}", old.plan, fmt::ago(Some(new.since), now)))
}

/// One line per period for the Machines account list, newest first.
pub fn history_lines(a: &Account) -> impl Iterator<Item = String> + '_ {
    a.plan_history.iter().rev().map(|p| {
        format!(
            "{}  ·  {}  ·  {} on {}",
            p.since.with_timezone(&Local).format("%Y-%m-%d %H:%M"),
            p.plan,
            p.source,
            p.machine
        )
    })
}

/// An account's early (unscheduled) resets in range, per window.
fn early_resets(resets: &Resets, provider: Provider, account_id: Option<&str>) -> Vec<EarlyReset> {
    // (minutes, label) → (count, points given back)
    let mut by_window: BTreeMap<(u64, String), (usize, f64)> = BTreeMap::new();
    for u in &resets.unscheduled {
        if u.provider != provider || u.account_id.as_deref() != account_id {
            continue;
        }
        let e = by_window
            .entry((
                u.window_minutes,
                card_label(u.provider, u.window, u.window_minutes, &u.scope),
            ))
            .or_default();
        e.0 += 1;
        e.1 += u.before_percent;
    }
    by_window
        .into_iter()
        .map(|((_, label), (count, back))| EarlyReset {
            label,
            count,
            back: format!("+{}", pts(back)),
        })
        .collect()
}

/// `5h`, `weekly`, or the length in minutes.
pub fn window_name(kind: WindowKind, minutes: u64) -> String {
    match kind {
        WindowKind::FiveHour => "5h".into(),
        WindowKind::Weekly => "weekly".into(),
        WindowKind::Other => format!("{minutes}m"),
    }
}

/// A window's row label inside its account card: `5h`, `weekly`, or the
/// model of a model-scoped limit (`Fable`; `Fable 5h` if not weekly).
pub fn row_label(f: &WindowForecast) -> String {
    card_label(f.provider, f.window, f.window_minutes, &f.scope)
}

/// [`scoped_label`], except for Antigravity, whose windows come in two
/// groups of models with a 5h and a weekly limit each: Gemini (the plan's
/// own windows, scope `""`) and Claude and GPT (`group:3p`), named for
/// their models (`Gemini 5h`, `Claude/GPT weekly`).
fn card_label(provider: Provider, window: WindowKind, minutes: u64, scope: &str) -> String {
    let w = window_name(window, minutes);
    match QuotaPool::for_meter(provider, scope) {
        Some(pool) if pool != QuotaPool::Plan => format!("{} {w}", pool.label()),
        _ => scoped_label(window, minutes, scope),
    }
}

pub fn scoped_label(window: WindowKind, minutes: u64, scope: &str) -> String {
    let w = window_name(window, minutes);
    match scope.split_once(':') {
        Some(("model", m)) if window == WindowKind::Weekly => m.to_string(),
        Some((_, x)) => format!("{x} {w}"),
        None if scope.is_empty() => w,
        None => format!("{scope} {w}"),
    }
}

/// `claude weekly`, `claude weekly Fable` (a model-scoped limit), with a
/// short account id when a provider has several accounts.
pub fn forecast_label(f: &WindowForecast, all: &[WindowForecast]) -> String {
    let w = window_name(f.window, f.window_minutes);
    let mut s = if let Some(pool) = QuotaPool::for_meter(f.provider, &f.scope)
        && pool != QuotaPool::Plan
    {
        format!("{} {} {w}", f.provider, pool.label())
    } else {
        let mut name = format!("{} {w}", f.provider);
        match f.scope.split_once(':') {
            Some(("model", m)) => name.push_str(&format!(" {m}")),
            Some((_, x)) => name.push_str(&format!(" ({x})")),
            None if f.scope.is_empty() => {}
            None => name.push_str(&format!(" {}", f.scope)),
        }
        name
    };
    let accounts: std::collections::BTreeSet<_> = all
        .iter()
        .filter(|o| o.provider == f.provider)
        .map(|o| o.account_id.as_deref())
        .collect();
    if accounts.len() > 1
        && let Some(a) = &f.account_id
    {
        s.push_str(&format!(" {}", a.chars().take(4).collect::<String>()));
    }
    s
}

/// Whether a window is idle: it starts at the next use. From the resets
/// endpoint, else read off the forecast (0% and no reset time).
pub fn is_idle(f: &WindowForecast, p: &PlanData) -> bool {
    let upcoming = p.resets.upcoming.iter().find(|u| {
        u.provider == f.provider
            && u.account_id == f.account_id
            && u.window_minutes == f.window_minutes
            && u.scope == f.scope
    });
    match upcoming {
        Some(u) => u.state == ResetState::NotStarted,
        None => !p.legacy && !f.stale && f.used_percent <= 0.0 && f.resets_at.is_none(),
    }
}

/// The meter's tone: faint when stale or idle, danger when it runs out
/// before it resets or is ≥ 90% used, warn ahead of pace (> 1.2×).
pub fn tone(f: &WindowForecast, idle: bool) -> Tone {
    if f.stale || idle {
        Tone::Faint
    } else if f.runs_out_at.is_some() || f.used_percent >= 90.0 {
        Tone::Danger
    } else if f.pace.is_some_and(|p| p > 1.2) {
        Tone::Warn
    } else {
        Tone::Normal
    }
}

pub fn window_row(f: &WindowForecast, p: &PlanData, now: DateTime<Utc>) -> WindowRow {
    let idle = is_idle(f, p);
    let tone = tone(f, idle);
    let pace = match f.pace {
        // (`0.0× pace` says nothing: left out.)
        Some(v) if !(f.stale || idle) && v >= 0.05 => Some((format!("{v:.1}× pace"), v > 1.2)),
        _ => None,
    };
    let (pct, pct_tone) = if f.stale {
        ("–".to_string(), Tone::Faint)
    } else if idle {
        ("0%".to_string(), Tone::Faint)
    } else {
        (format!("{:.0}%", f.used_percent.clamp(0.0, 999.0)), tone)
    };
    WindowRow {
        label: row_label(f),
        used: if f.stale { 0.0 } else { f.used_percent },
        tone,
        pct,
        pct_tone,
        pace,
        tail: if idle {
            ("not started".into(), Tone::Faint)
        } else {
            tail(f, now)
        },
        // Antigravity's windows show even before they start (both groups,
        // Gemini and Claude/GPT, stay in view); others fold while idle.
        idle: idle && f.provider != Provider::Antigravity,
    }
}

/// A local time: `14:30` today, `Wed 14:30` within six days, else the date.
pub fn when(t: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let l = t.with_timezone(&Local);
    if l.date_naive() == now.with_timezone(&Local).date_naive() {
        l.format("%H:%M").to_string()
    } else if (t - now).num_days().abs() < 6 {
        l.format("%a %H:%M").to_string()
    } else {
        l.format("%b %d").to_string()
    }
}

/// `↻ 2h 10m` (resets in), `out Wed 04:44` (runs out at the current pace;
/// `~` from the window average), `full · ↻ 2h` (already used up).
pub fn tail(f: &WindowForecast, now: DateTime<Utc>) -> (String, Tone) {
    if f.stale {
        return ("↻ reset".into(), Tone::Faint);
    }
    let resets = f.resets_at.map(|t| format!("↻ {}", fmt::left(t, now)));
    let avg = if f.basis == ForecastBasis::WindowAverage {
        "~"
    } else {
        ""
    };
    match f.runs_out_at {
        Some(t) if t <= f.observed_at => (
            match resets {
                Some(r) => format!("full · {r}"),
                None => "full".into(),
            },
            Tone::Danger,
        ),
        Some(t) if t <= now => (format!("out {avg}{}?", when(t, now)), Tone::Danger),
        Some(t) => (format!("out {avg}{}", when(t, now)), Tone::Danger),
        None => (resets.unwrap_or_default(), Tone::Faint),
    }
}

/// Plan points: one decimal below 10 (`4.9%`, `25%`).
pub fn pts(v: f64) -> String {
    if v.abs() < 10.0 {
        format!("{v:.1}%")
    } else {
        format!("{v:.0}%")
    }
}

/// An allocation's limit: `$50`, `25%`.
pub fn limit_text(l: &Limit) -> String {
    match l {
        Limit::Usd(v) => fmt::usd(*v),
        Limit::Percent(v) => format!("{v}%"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn forecast(provider: Provider, minutes: u64, scope: &str, used: f64) -> WindowForecast {
        WindowForecast {
            provider,
            account_id: Some("acct".into()),
            window: if minutes == 300 {
                WindowKind::FiveHour
            } else {
                WindowKind::Weekly
            },
            window_minutes: minutes,
            scope: scope.into(),
            plan: None,
            used_percent: used,
            observed_at: Utc::now(),
            resets_at: None,
            window_start: None,
            elapsed_fraction: None,
            pace: None,
            rate_percent_per_hour: None,
            projected_at_reset: None,
            runs_out_at: None,
            basis: ForecastBasis::Insufficient,
            stale: false,
            readings: 0,
        }
    }

    #[test]
    fn unidentified_plan_uses_the_newest_label_regardless_of_window_order() {
        let now = Utc::now();
        let mut old = forecast(Provider::Codex, 300, "", 0.);
        old.account_id = None;
        old.plan = Some("plus".into());
        old.observed_at = now - chrono::Duration::days(30);
        let mut weekly = forecast(Provider::Codex, 10080, "", 12.);
        weekly.account_id = None;
        weekly.plan = Some("prolite".into());
        let mut p = PlanData {
            forecasts: vec![old, weekly],
            legacy: false,
            misc: vec![],
            resets: Resets::default(),
        };
        for _ in 0..2 {
            let result = cards(&p, &[], &[], now);
            assert_eq!(result.len(), 1);
            assert_eq!(result[0].plan.as_deref(), Some("prolite"));
            p.forecasts.reverse();
        }
    }

    #[test]
    fn recent_change_lasts_one_day_and_is_provider_specific() {
        let now = Utc::now();
        let period = |label: &str, hours| tracti_model::PlanPeriod {
            plan: label.into(),
            tier: None,
            source: "codex_api".into(),
            machine: "local".into(),
            since: now - chrono::Duration::hours(hours),
            last_observed: now,
        };
        let mut account = Account {
            provider: Provider::Codex,
            account_id: "acct".into(),
            plan: Some("Pro Lite".into()),
            tier: None,
            label: None,
            machines: vec![],
            source: None,
            detected_at: now,
            plan_history: vec![period("Plus", 100), period("Pro Lite", 1)],
        };
        assert_eq!(
            recent_change(&account, now).as_deref(),
            Some("from Plus · 1h ago")
        );
        assert!(recent_change(&account, now + chrono::Duration::hours(23)).is_none());
        let p = PlanData {
            forecasts: vec![forecast(Provider::Claude, 10080, "", 1.)],
            legacy: false,
            misc: vec![],
            resets: Resets::default(),
        };
        assert!(
            cards(&p, &[], std::slice::from_ref(&account), now)[0]
                .plan
                .is_none()
        );
        account.plan_history.pop();
        assert!(recent_change(&account, now).is_none());
    }

    #[test]
    fn forecasts_name_each_quota_pool_and_keep_the_window_of_a_model_limit() {
        for (provider, scope, label) in [
            (Provider::Claude, "model:Fable", "claude weekly Fable"),
            (Provider::Antigravity, "", "antigravity Gemini weekly"),
            (
                Provider::Antigravity,
                "group:3p",
                "antigravity Claude/GPT weekly",
            ),
        ] {
            let f = forecast(provider, 10080, scope, 5.);
            assert_eq!(forecast_label(&f, &[]), label);
        }
    }

    #[test]
    fn antigravity_cards_show_both_model_groups_even_when_idle() {
        let p = PlanData {
            // API order: by window, then scope.
            forecasts: vec![
                forecast(Provider::Antigravity, 300, "", 12.0),
                forecast(Provider::Antigravity, 300, "group:3p", 0.0),
                forecast(Provider::Antigravity, 10080, "", 3.0),
                forecast(Provider::Antigravity, 10080, "group:3p", 0.0),
                forecast(Provider::Codex, 10080, "", 0.0),
            ],
            legacy: false,
            misc: Vec::new(),
            resets: Resets::default(),
        };
        let cards = cards(&p, &[], &[], Utc::now());
        let agy = &cards[0];
        assert_eq!(agy.provider, Provider::Antigravity);
        let labels: Vec<_> = agy.windows.iter().map(|w| w.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "Gemini 5h",
                "Gemini weekly",
                "Claude/GPT 5h",
                "Claude/GPT weekly"
            ]
        );
        assert_eq!(agy.windows[0].pct, "12%");
        let idle = &agy.windows[2..];
        assert!(idle.iter().all(|w| !w.idle && w.pct == "0%"));
        assert_eq!(idle[0].tail.0, "not started");
        // Other providers still fold an idle window.
        assert!(cards[1].windows[0].idle);
    }
}
