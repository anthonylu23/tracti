//! Meter history and pace forecasts (`meter_history`, `forecast`).
//!
//! A forecast looks at one meter's current window instance (the readings
//! sharing the latest reading's reset time, see
//! [`tracti_store::history::window_instances`]):
//!
//! - **Pace** is the share used over the share of the window elapsed at the
//!   latest reading (`used / (100 × elapsed)`; 1.0 is an even pace). It is
//!   left out until a minimum part of the window has elapsed
//!   ([`min_elapsed`]), where it would be noise.
//! - **Rate** (`readings` basis) is the change over the last stretch of the
//!   window ([`lookback`]: 1 h for the 5-hour window, 24 h for the weekly
//!   one), from the value held at the start of the stretch (the last
//!   reading at or before it) to the latest reading. Readings are a step
//!   function: Codex logs a reading only when Codex is used, so a gap means
//!   no change, and a least-squares fit would overweight a burst of
//!   closely spaced readings. It needs a change of at least
//!   [`PRECISION`] points over at least a quarter of the stretch.
//!   Otherwise (flat, too few readings, a window younger than the stretch,
//!   or readings that go down) the **window average** (used / hours
//!   elapsed) is the rate, once [`min_elapsed`] has passed; else the basis
//!   is `insufficient`.
//! - **Projection** extrapolates the rate from the latest reading to the
//!   reset; `runs_out_at` is when that crosses 100%, if before the reset.
//!   A window already at 100% "ran out" at its first reading at 100%.
//! - A meter whose latest reading's window has reset is **stale**: its
//!   percentage is the old window's, and nothing is projected.
//! - Without a reset time there is no window start, pace or projection; a
//!   readings-based rate is still given when available.

use crate::Engine;
use chrono::{DateTime, Duration, Utc};
use tracti_model::api::ApiResult;
use tracti_model::{
    ApiError, ForecastBasis, ForecastQuery, MeterHistoryQuery, MeterPoint, MeterSeries,
    MeterWindow, RESET_TOLERANCE_SECS, WindowForecast,
};
use tracti_store::history::window_instances;

/// Smallest change (percentage points) a readings-based rate needs:
/// providers report whole percents.
pub(crate) const PRECISION: f64 = 1.0;

/// How far back the readings-based rate looks: a fifth of the window,
/// between 1 and 24 hours.
pub(crate) fn lookback(window_minutes: u64) -> Duration {
    Duration::minutes((window_minutes / 5).clamp(60, 24 * 60) as i64)
}

/// Elapsed time before pace and the window average mean anything: 1% of
/// the window, at least 5 minutes.
pub(crate) fn min_elapsed(window_minutes: u64) -> Duration {
    Duration::seconds(((window_minutes * 60) / 100).max(300) as i64)
}

fn internal(e: anyhow::Error) -> ApiError {
    ApiError::internal(format!("{e:#}"))
}

fn hours(d: Duration) -> f64 {
    d.num_milliseconds() as f64 / 3_600_000.0
}

impl Engine {
    pub(crate) fn meter_history_impl(&self, q: &MeterHistoryQuery) -> ApiResult<Vec<MeterSeries>> {
        if let (Some(f), Some(t)) = (q.from, q.to)
            && f > t
        {
            return Err(ApiError::invalid("`from` is after `to`"));
        }
        self.store.meter_series(q).map_err(internal)
    }

    pub(crate) fn forecast_impl(&self, q: &ForecastQuery) -> ApiResult<Vec<WindowForecast>> {
        let now = Utc::now();
        let mut out = Vec::new();
        for m in self.store.meters().map_err(internal)? {
            if m.scope.starts_with("surface:")
                || q.provider.is_some_and(|p| p != m.provider)
                || q.account_id.is_some() && q.account_id != m.account_id
            {
                continue;
            }
            let window = Duration::minutes(m.window_minutes as i64);
            let from = match m.resets_at {
                Some(r) => r.min(m.observed_at) - window - Duration::seconds(RESET_TOLERANCE_SECS),
                None => m.observed_at - window,
            };
            let hq = MeterHistoryQuery {
                provider: Some(m.provider),
                account_id: m.account_id.clone(),
                window_minutes: Some(m.window_minutes),
                scope: Some(m.scope.clone()),
                from: Some(from),
                to: None,
            };
            let series = self.store.meter_series(&hq).map_err(internal)?;
            let points = series
                .into_iter()
                .find(|s| s.account_id == m.account_id)
                .map(|s| s.points)
                .unwrap_or_default();
            let change = match &m.account_id {
                Some(id) => self.store.plan_change(m.provider, id).map_err(internal)?,
                None => None,
            };
            out.push(forecast_window(&m, &points, now, change));
        }
        Ok(out)
    }
}

/// The forecast of meter `m` (its latest reading) from its recent
/// `points` (oldest first; they may reach back past the current window).
pub(crate) fn forecast_window(
    m: &MeterWindow,
    points: &[MeterPoint],
    now: DateTime<Utc>,
    change: Option<DateTime<Utc>>,
) -> WindowForecast {
    let window = Duration::minutes(m.window_minutes as i64);
    // The current instance: the one holding the latest reading.
    let instances = window_instances(points, m.window_minutes);
    let current: Vec<&MeterPoint> = instances
        .iter()
        .rev()
        .find(|i| {
            i.readings(points)
                .any(|p| p.observed_at == m.observed_at && p.used_percent == m.used_percent)
        })
        .map(|i| {
            i.readings(points)
                .filter(|p| p.observed_at <= m.observed_at)
                .collect()
        })
        .unwrap_or_default();

    let mut f = WindowForecast {
        provider: m.provider,
        account_id: m.account_id.clone(),
        window: m.window,
        window_minutes: m.window_minutes,
        scope: m.scope.clone(),
        plan: m.plan.clone(),
        used_percent: m.used_percent,
        observed_at: m.observed_at,
        resets_at: m.resets_at,
        window_start: m.resets_at.map(|r| r - window),
        elapsed_fraction: None,
        pace: None,
        rate_percent_per_hour: None,
        projected_at_reset: None,
        runs_out_at: None,
        basis: ForecastBasis::Insufficient,
        stale: m.resets_at.is_some_and(|r| r <= now),
        readings: current.len().max(1),
    };
    // The nominal start may belong to the previous subscription, even
    // when the provider kept the same reset. Avoid averaging across it.
    let changed = change
        .zip(f.window_start)
        .is_some_and(|(at, start)| at > start + Duration::seconds(RESET_TOLERANCE_SECS));
    let elapsed = f
        .window_start
        .map(|s| (m.observed_at - s).clamp(Duration::zero(), window));
    f.elapsed_fraction = elapsed.map(|e| hours(e) / hours(window));
    if f.stale {
        return f;
    }
    let elapsed = elapsed.filter(|&e| !changed && e >= min_elapsed(m.window_minutes));
    if elapsed.is_some() {
        f.pace = f
            .elapsed_fraction
            .map(|frac| m.used_percent / (100.0 * frac));
    }

    // Rate: change over the lookback stretch, else the window average.
    let t0 = m.observed_at - lookback(m.window_minutes);
    let young = f.window_start.is_some_and(|s| s >= t0);
    let anchor = if young {
        None
    } else {
        current
            .iter()
            .rev()
            .find(|p| p.observed_at <= t0)
            .map(|p| (t0, p.used_percent))
            .or_else(|| current.first().map(|p| (p.observed_at, p.used_percent)))
    };
    let trend = anchor.and_then(|(t, u)| {
        let span = m.observed_at - t;
        let change = m.used_percent - u;
        (span >= lookback(m.window_minutes) / 4 && change >= PRECISION)
            .then(|| change / hours(span))
    });
    if let Some(rate) = trend {
        f.rate_percent_per_hour = Some(rate);
        f.basis = ForecastBasis::Readings;
    } else if let Some(e) = elapsed {
        f.rate_percent_per_hour = Some((m.used_percent / hours(e)).max(0.0));
        f.basis = ForecastBasis::WindowAverage;
    }

    if m.used_percent >= 100.0 {
        f.runs_out_at = current
            .iter()
            .find(|p| p.used_percent >= 100.0)
            .map_or(Some(m.observed_at), |p| Some(p.observed_at));
        f.projected_at_reset = m.resets_at.map(|_| m.used_percent);
        return f;
    }
    let (Some(rate), Some(resets)) = (f.rate_percent_per_hour, m.resets_at) else {
        return f;
    };
    let left = hours((resets - m.observed_at).max(Duration::zero()));
    f.projected_at_reset = Some(m.used_percent + rate * left);
    if rate > 0.0 {
        let to_full = (100.0 - m.used_percent) / rate;
        if to_full < left {
            f.runs_out_at =
                Some(m.observed_at + Duration::milliseconds((to_full * 3_600_000.0) as i64));
        }
    }
    f
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracti_model::{Provider, WindowKind};

    fn t(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn pt(observed: DateTime<Utc>, used: f64, resets: Option<DateTime<Utc>>) -> MeterPoint {
        MeterPoint {
            plan: None,
            plan_since: None,
            observed_at: observed,
            used_percent: used,
            resets_at: resets,
            source: "test".into(),
            machine: "m".into(),
        }
    }

    fn latest(points: &[MeterPoint], minutes: u64) -> MeterWindow {
        let p = points.last().unwrap();
        MeterWindow {
            provider: Provider::Claude,
            account_id: Some("A".into()),
            window: WindowKind::from_minutes(minutes),
            window_minutes: minutes,
            scope: String::new(),
            used_percent: p.used_percent,
            resets_at: p.resets_at,
            observed_at: p.observed_at,
            plan: None,
            source: "test".into(),
            machine: "m".into(),
        }
    }

    fn run(points: &[MeterPoint], minutes: u64, now: DateTime<Utc>) -> WindowForecast {
        forecast_window(&latest(points, minutes), points, now, None)
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-4
    }

    /// 5-hour window 10:00–15:00, polled every 5 minutes at 10%/h.
    fn steady(until_min: i64) -> Vec<MeterPoint> {
        let start = t("2026-12-01T10:00:00Z");
        let reset = t("2026-12-01T15:00:00Z");
        (1..=until_min / 5)
            .map(|k| {
                let at = start + Duration::minutes(5 * k);
                let used = (10.0 * (5 * k) as f64 / 60.0).floor();
                pt(at, used, Some(reset + Duration::microseconds(k * 37)))
            })
            .collect()
    }

    #[test]
    fn steady_burn_is_on_pace() {
        let pts = steady(150); // 2.5 h in, 25%
        let f = run(&pts, 300, t("2026-12-01T12:31:00Z"));
        assert!(!f.stale);
        assert_eq!(f.basis, ForecastBasis::Readings);
        assert_eq!(f.readings, 30, "jittered resets are one window");
        assert!(close(f.elapsed_fraction.unwrap(), 0.5));
        assert!(close(f.pace.unwrap(), 0.5), "25% at half time: {f:?}");
        assert!(close(f.rate_percent_per_hour.unwrap(), 10.0), "{f:?}");
        assert!(close(f.projected_at_reset.unwrap(), 50.0));
        assert_eq!(f.runs_out_at, None);
        assert_eq!(f.window_start, Some(t("2026-12-01T10:00:00.00111Z")));
    }

    #[test]
    fn a_burst_runs_out_before_the_reset() {
        let reset = t("2026-12-01T15:00:00Z");
        let mut pts = vec![
            pt(t("2026-12-01T10:30:00Z"), 5.0, Some(reset)),
            pt(t("2026-12-01T11:00:00Z"), 10.0, Some(reset)),
        ];
        // 10% → 40% in the last 30 minutes, readings 2 minutes apart.
        for k in 1..=15 {
            pts.push(pt(
                t("2026-12-01T11:30:00Z") + Duration::minutes(2 * k),
                10.0 + 2.0 * k as f64,
                Some(reset),
            ));
        }
        let f = run(&pts, 300, t("2026-12-01T12:00:00Z"));
        assert_eq!(f.basis, ForecastBasis::Readings);
        // Held at 10% from 11:00 to 11:30, then +30: 30 points in the hour.
        assert!(close(f.rate_percent_per_hour.unwrap(), 30.0), "{f:?}");
        assert!(close(f.pace.unwrap(), 1.0));
        assert!(close(f.projected_at_reset.unwrap(), 130.0));
        assert_eq!(f.runs_out_at, Some(t("2026-12-01T14:00:00Z")));
    }

    #[test]
    fn a_stale_window_projects_nothing() {
        let reset = t("2026-12-01T15:00:00Z");
        let pts = vec![
            pt(t("2026-12-01T12:00:00Z"), 30.0, Some(reset)),
            pt(t("2026-12-01T13:00:00Z"), 51.0, Some(reset)),
        ];
        let f = run(&pts, 300, t("2026-12-01T20:00:00Z"));
        assert!(f.stale);
        assert_eq!(f.used_percent, 51.0);
        assert_eq!(f.basis, ForecastBasis::Insufficient);
        assert_eq!(
            (
                f.pace,
                f.rate_percent_per_hour,
                f.projected_at_reset,
                f.runs_out_at
            ),
            (None, None, None, None)
        );
    }

    #[test]
    fn a_reset_mid_series_only_counts_the_new_window() {
        let old = t("2026-12-01T15:00:00Z");
        let new = t("2026-12-01T20:00:00Z");
        let pts = vec![
            pt(t("2026-12-01T13:00:00Z"), 70.0, Some(old)),
            pt(t("2026-12-01T14:50:00Z"), 95.0, Some(old)),
            pt(t("2026-12-01T15:10:00Z"), 2.0, Some(new)),
            pt(t("2026-12-01T15:40:00Z"), 6.0, Some(new)),
        ];
        let f = run(&pts, 300, t("2026-12-01T15:41:00Z"));
        assert_eq!(f.readings, 2);
        // The window is younger than the 1 h stretch: window average.
        assert_eq!(f.basis, ForecastBasis::WindowAverage);
        assert!(close(f.rate_percent_per_hour.unwrap(), 6.0 / (40.0 / 60.0)));
        assert!(close(f.elapsed_fraction.unwrap(), 40.0 / 300.0));
    }

    #[test]
    fn flat_readings_fall_back_to_the_window_average() {
        let reset = t("2026-12-08T00:00:00Z"); // weekly window from 12-01
        let pts: Vec<_> = (0..8)
            .map(|h| {
                pt(
                    t("2026-12-03T00:00:00Z") + Duration::hours(h * 4),
                    48.0,
                    Some(reset),
                )
            })
            .collect();
        let f = run(&pts, 10080, t("2026-12-04T05:00:00Z"));
        assert_eq!(f.basis, ForecastBasis::WindowAverage);
        let elapsed_h = 3.0 * 24.0 + 4.0;
        assert!(close(f.rate_percent_per_hour.unwrap(), 48.0 / elapsed_h));
        assert!(close(
            f.projected_at_reset.unwrap(),
            48.0 + 48.0 / elapsed_h * (168.0 - elapsed_h)
        ));
        // 52 points left at ≈0.63 %/h is ≈82 h, inside the 92 h left.
        assert_eq!(
            f.runs_out_at
                .map(|r| (r - t("2026-12-04T04:00:00Z")).num_hours()),
            Some(82)
        );
    }

    #[test]
    fn through_the_api() {
        use crate::EngineOptions;
        use tracti_model::{MeterReading, TractiApi};
        let dir = tempfile::tempdir().unwrap();
        let mut e = Engine::open(EngineOptions {
            db: Some(dir.path().join("tracti.db")),
            config: Some(dir.path().join("config.toml")),
            roots: Some(tracti_collect::Roots::under(dir.path())),
            machine: Some("testbox".into()),
        })
        .unwrap();
        let now = Utc::now();
        let reset = now + Duration::hours(2);
        let r = |scope: &str, ago_min: i64, used: f64| MeterReading {
            provider: Provider::Claude,
            account_id: Some("A".into()),
            window_minutes: 300,
            scope: scope.into(),
            used_percent: used,
            resets_at: Some(reset),
            observed_at: now - Duration::minutes(ago_min),
            plan: Some("max".into()),
            source: "claude_oauth_usage".into(),
        };
        e.store
            .tx(|tx| {
                for (ago, used) in [(120, 10.0), (60, 30.0), (0, 50.0)] {
                    tx.insert_meter(&r("", ago, used), "testbox")?;
                    tx.insert_meter(&r("surface:chat", ago, used / 2.0), "testbox")?;
                }
                Ok(())
            })
            .unwrap();

        let f = e.forecast(&ForecastQuery::default()).unwrap();
        assert_eq!(f.len(), 1, "surface shares are not forecast");
        assert_eq!(f[0].basis, ForecastBasis::Readings);
        assert!(close(f[0].rate_percent_per_hour.unwrap(), 20.0));
        assert!(close(f[0].pace.unwrap(), 50.0 / 60.0));
        assert_eq!(f[0].readings, 3);
        let other = ForecastQuery {
            account_id: Some("B".into()),
            ..Default::default()
        };
        assert!(e.forecast(&other).unwrap().is_empty());

        let h = e.meter_history(&MeterHistoryQuery::default()).unwrap();
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].points.len(), 3);
        assert_eq!(h[0].periods.len(), 1);
        let bad = MeterHistoryQuery {
            from: Some(now),
            to: Some(now - Duration::hours(1)),
            ..Default::default()
        };
        assert!(e.meter_history(&bad).is_err());
    }

    #[test]
    fn exhausted_and_unknown_windows() {
        let reset = t("2026-12-01T15:00:00Z");
        let pts = vec![
            pt(t("2026-12-01T11:00:00Z"), 80.0, Some(reset)),
            pt(t("2026-12-01T12:00:00Z"), 100.0, Some(reset)),
            pt(t("2026-12-01T12:30:00Z"), 100.0, Some(reset)),
        ];
        let f = run(&pts, 300, t("2026-12-01T12:31:00Z"));
        assert_eq!(f.runs_out_at, Some(t("2026-12-01T12:00:00Z")));
        assert_eq!(f.projected_at_reset, Some(100.0));

        // At the very start of the window: nothing to go on.
        let start = vec![pt(t("2026-12-01T10:00:00Z"), 0.0, Some(reset))];
        let f = run(&start, 300, t("2026-12-01T10:01:00Z"));
        assert_eq!(f.basis, ForecastBasis::Insufficient);
        assert_eq!(f.pace, None);
        assert_eq!(f.elapsed_fraction, Some(0.0));

        // No reset time: a readings rate, but no window or projection.
        let none = vec![
            pt(t("2026-12-01T10:00:00Z"), 10.0, None),
            pt(t("2026-12-01T11:00:00Z"), 20.0, None),
        ];
        let f = run(&none, 300, t("2026-12-01T11:01:00Z"));
        assert_eq!(f.basis, ForecastBasis::Readings);
        assert!(close(f.rate_percent_per_hour.unwrap(), 10.0));
        assert_eq!(
            (f.window_start, f.pace, f.projected_at_reset),
            (None, None, None)
        );
    }
}
