//! `GET /v1/resets`: the next reset of each plan window, and windows that
//! reset before their scheduled time (unscheduled or bonus resets).

use crate::Engine;
use chrono::{DateTime, Duration, Utc};
use tracti_model::api::ApiResult;
use tracti_model::{
    ApiError, MeterHistoryQuery, MeterSeries, MeterWindow, RESET_TOLERANCE_SECS, ResetState,
    Resets, ResetsQuery, UNSCHEDULED_MIN_EARLY_MINUTES, UnscheduledReset, UpcomingReset,
};
use tracti_store::history::window_instances;

fn internal(e: anyhow::Error) -> ApiError {
    ApiError::internal(format!("{e:#}"))
}

/// Surface shares reset with their window: not listed on their own.
fn listed(scope: &str) -> bool {
    !scope.starts_with("surface:")
}

impl Engine {
    pub(crate) fn resets_impl(&self, q: &ResetsQuery) -> ApiResult<Resets> {
        if let (Some(f), Some(t)) = (q.from, q.to)
            && f > t
        {
            return Err(ApiError::invalid("`from` is after `to`"));
        }
        let now = Utc::now();
        let wanted = |provider, account: &Option<String>| {
            q.provider.is_none_or(|p| p == provider)
                && (q.account_id.is_none() || q.account_id == *account)
        };

        let mut upcoming: Vec<UpcomingReset> = self
            .store
            .meters()
            .map_err(internal)?
            .iter()
            .filter(|m| listed(&m.scope) && wanted(m.provider, &m.account_id))
            .map(|m| upcoming_reset(m, now))
            .collect();
        upcoming.sort_by(|a, b| {
            (a.provider, &a.account_id, a.window_minutes, &a.scope).cmp(&(
                b.provider,
                &b.account_id,
                b.window_minutes,
                &b.scope,
            ))
        });

        // A reset inside the range ends a window that began up to one
        // window length (at most a week) before it.
        let hq = MeterHistoryQuery {
            provider: q.provider,
            account_id: q.account_id.clone(),
            window_minutes: None,
            scope: None,
            from: q.from.map(|f| f - Duration::days(8)),
            to: q.to,
        };
        let series = self.store.meter_series(&hq).map_err(internal)?;
        let mut unscheduled: Vec<UnscheduledReset> = series
            .iter()
            .filter(|s| listed(&s.scope))
            .flat_map(unscheduled_resets)
            .filter(|r| q.from.is_none_or(|f| r.reset_by >= f))
            .filter(|r| q.to.is_none_or(|t| r.reset_by < t))
            .collect();
        unscheduled.sort_by(|a, b| {
            (
                b.reset_by,
                a.provider,
                &a.account_id,
                a.window_minutes,
                &a.scope,
            )
                .cmp(&(
                    a.reset_by,
                    b.provider,
                    &b.account_id,
                    b.window_minutes,
                    &b.scope,
                ))
        });
        Ok(Resets {
            upcoming,
            unscheduled,
        })
    }
}

/// The next reset of a meter from its latest reading (whose `resets_at` is
/// already `None` for an idle window).
pub(crate) fn upcoming_reset(m: &MeterWindow, now: DateTime<Utc>) -> UpcomingReset {
    let state = match m.resets_at {
        Some(r) if r > now => ResetState::Scheduled,
        Some(_) => ResetState::Passed,
        None if m.used_percent <= 0.0 => ResetState::NotStarted,
        None => ResetState::Unknown,
    };
    UpcomingReset {
        provider: m.provider,
        account_id: m.account_id.clone(),
        window: m.window,
        window_minutes: m.window_minutes,
        scope: m.scope.clone(),
        plan: m.plan.clone(),
        state,
        resets_at: m.resets_at,
        used_percent: m.used_percent,
        observed_at: m.observed_at,
    }
}

/// Windows of one meter that a later window replaced at least
/// [`UNSCHEDULED_MIN_EARLY_MINUTES`] before their reset time while some of
/// them was used, oldest first.
pub(crate) fn unscheduled_resets(s: &MeterSeries) -> Vec<UnscheduledReset> {
    let instances: Vec<_> = window_instances(&s.points, s.window_minutes)
        .into_iter()
        .filter(|i| i.period.start.is_some())
        .collect();
    let min_early = Duration::minutes(UNSCHEDULED_MIN_EARLY_MINUTES);
    let tol = Duration::seconds(RESET_TOLERANCE_SECS);
    let mut out = Vec::new();
    for pair in instances.windows(2) {
        let (old, new) = (&pair[0], &pair[1]);
        let (Some(scheduled), Some(started)) = (old.period.resets_at, new.period.start) else {
            continue;
        };
        if started > scheduled - min_early {
            continue; // on schedule (or within the provider's jitter)
        }
        let Some(after) = new.readings(&s.points).next() else {
            continue;
        };
        // A subscription change can replace a window early. That is not
        // a bonus reset, even when the new window kept the old duration.
        if old
            .readings(&s.points)
            .next()
            .is_some_and(|p| p.plan_since != after.plan_since)
        {
            continue;
        }
        // The old window's peak before the new one began (its latest
        // reading at that peak): what the reset gave back. A stale snapshot
        // of it logged later does not count.
        let mut before: Option<&tracti_model::MeterPoint> = None;
        for p in old
            .readings(&s.points)
            .filter(|p| p.observed_at <= started + tol)
        {
            if before.is_none_or(|b| p.used_percent >= b.used_percent) {
                before = Some(p);
            }
        }
        // Nothing used, nothing reset (a re-anchored idle window).
        let Some(before) = before.filter(|b| b.used_percent > 0.0) else {
            continue;
        };
        out.push(UnscheduledReset {
            provider: s.provider,
            account_id: s.account_id.clone(),
            window: s.window,
            window_minutes: s.window_minutes,
            scope: s.scope.clone(),
            plan: after.plan.clone().or_else(|| s.plan.clone()),
            reset_by: started,
            scheduled_at: scheduled,
            before_percent: before.used_percent,
            before_observed: before.observed_at,
            after_percent: after.used_percent,
            after_observed: after.observed_at,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracti_model::{MeterPoint, Provider, WindowKind};

    fn t(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn pt(observed: &str, used: f64, resets: &str) -> MeterPoint {
        MeterPoint {
            plan: None,
            plan_since: None,
            observed_at: t(observed),
            used_percent: used,
            resets_at: Some(t(resets)),
            source: "codex_log".into(),
            machine: "m".into(),
        }
    }

    fn series(minutes: u64, points: Vec<MeterPoint>) -> MeterSeries {
        MeterSeries {
            provider: Provider::Codex,
            account_id: Some("A".into()),
            window: WindowKind::from_minutes(minutes),
            window_minutes: minutes,
            scope: String::new(),
            plan: Some("plus".into()),
            points,
            periods: Vec::new(),
        }
    }

    #[test]
    fn a_window_replaced_days_early_is_an_unscheduled_reset() {
        // Weekly window due Dec 9 06:12; a new one starts Dec 3 06:03.
        let s = series(
            10080,
            vec![
                pt("2026-12-02T07:00:00Z", 20.0, "2026-12-09T06:12:00Z"),
                pt("2026-12-03T05:59:00Z", 49.0, "2026-12-09T06:12:05Z"),
                pt("2026-12-03T06:07:00Z", 1.0, "2026-12-10T06:03:00Z"),
                pt("2026-12-03T09:00:00Z", 4.0, "2026-12-10T06:03:02Z"),
            ],
        );
        let r = unscheduled_resets(&s);
        assert_eq!(r.len(), 1);
        let r = &r[0];
        assert_eq!(
            r.reset_by,
            t("2026-12-03T06:03:02Z"),
            "the latest jittered reset"
        );
        assert_eq!(r.scheduled_at, t("2026-12-09T06:12:05Z"));
        assert_eq!((r.before_percent, r.after_percent), (49.0, 1.0));
        assert_eq!(r.before_observed, t("2026-12-03T05:59:00Z"));
        assert_eq!(r.plan.as_deref(), Some("plus"));
    }

    #[test]
    fn before_is_the_peak_and_an_unused_window_is_skipped() {
        let s = series(
            10080,
            vec![
                pt("2026-12-01T00:00:00Z", 12.0, "2026-12-08T15:04:00Z"),
                // Already reset to 0, still showing the old reset time.
                pt("2026-12-02T05:00:00Z", 0.0, "2026-12-08T15:04:00Z"),
                pt("2026-12-02T06:13:00Z", 1.0, "2026-12-09T06:12:00Z"),
                // Re-anchored again while nothing was used: not a reset.
                pt("2026-12-02T07:00:00Z", 0.0, "2026-12-08T09:00:00Z"),
            ],
        );
        let r = unscheduled_resets(&s);
        assert_eq!(r.len(), 1, "{r:?}");
        assert_eq!(r[0].before_percent, 12.0);
        assert_eq!(r[0].before_observed, t("2026-12-01T00:00:00Z"));
    }

    #[test]
    fn on_schedule_and_jittered_resets_are_not_reported() {
        let s = series(
            300,
            vec![
                pt("2026-12-03T08:00:00Z", 60.0, "2026-12-03T10:00:00Z"),
                // Next window starts after the old one reset.
                pt("2026-12-03T11:00:00Z", 5.0, "2026-12-03T15:30:00Z"),
                // A window starting 2 minutes before the old reset: jitter.
                pt("2026-12-03T15:29:00Z", 70.0, "2026-12-03T15:30:01Z"),
                pt("2026-12-03T15:40:00Z", 2.0, "2026-12-03T20:28:00Z"),
            ],
        );
        assert!(unscheduled_resets(&s).is_empty());
    }

    #[test]
    fn upcoming_states() {
        let now = t("2026-12-06T12:00:00Z");
        let m = |used: f64, resets: Option<&str>| MeterWindow {
            provider: Provider::Claude,
            account_id: Some("A".into()),
            window: WindowKind::FiveHour,
            window_minutes: 300,
            scope: String::new(),
            used_percent: used,
            resets_at: resets.map(t),
            observed_at: t("2026-12-06T11:00:00Z"),
            plan: None,
            source: "x".into(),
            machine: "m".into(),
        };
        let state = |w: MeterWindow| upcoming_reset(&w, now).state;
        assert_eq!(
            state(m(30.0, Some("2026-12-06T14:00:00Z"))),
            ResetState::Scheduled
        );
        assert_eq!(
            state(m(30.0, Some("2026-12-06T11:30:00Z"))),
            ResetState::Passed
        );
        assert_eq!(state(m(0.0, None)), ResetState::NotStarted);
        assert_eq!(state(m(30.0, None)), ResetState::Unknown);
    }
}
