//! Meter history: readings of each meter over time, grouped into window
//! instances.
//!
//! [`Store::meter_series`] answers `GET /v1/meters/history`; the pure
//! [`window_instances`] groups one meter's readings into the instances of
//! its window (readings sharing a reset time), for forecasts and for
//! anything else that reasons about one window at a time.

use crate::{Store, from_ms, ms, parse_provider, provider_col};
use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use rusqlite::types::Value;
use tracti_model::{
    MeterHistoryQuery, MeterPeriod, MeterPoint, MeterSeries, RESET_TOLERANCE_SECS, WindowKind,
};

impl Store {
    /// One series per (provider, account, window length, scope) matching
    /// `q`, ordered by those keys; points oldest first, with their window
    /// instances in `periods`.
    pub fn meter_series(&self, q: &MeterHistoryQuery) -> Result<Vec<MeterSeries>> {
        // Only the filters present go into the SQL, so the index on
        // (provider, account_id, window_minutes, scope, observed_at, …)
        // serves both the lookup and the order.
        let mut sql = String::from(
            "SELECT provider, account_id, window_minutes, scope, used_percent, resets_at, observed_at, plan, source, machine
             FROM meter_readings WHERE 1 = 1",
        );
        let mut args: Vec<Value> = Vec::new();
        let mut cond = |sql: &mut String, clause: &str, v: Value| {
            args.push(v);
            sql.push_str(&format!(" AND {clause} ?{}", args.len()));
        };
        if let Some(p) = q.provider {
            cond(&mut sql, "provider =", provider_col(p).to_string().into());
        }
        if let Some(a) = &q.account_id {
            cond(&mut sql, "account_id =", a.clone().into());
        }
        if let Some(w) = q.window_minutes {
            cond(&mut sql, "window_minutes =", (w as i64).into());
        }
        if let Some(s) = &q.scope {
            cond(&mut sql, "scope =", s.clone().into());
        }
        if let Some(t) = q.from {
            cond(&mut sql, "observed_at >=", ms(t).into());
        }
        if let Some(t) = q.to {
            cond(&mut sql, "observed_at <", ms(t).into());
        }
        // The UNIQUE key (…, observed_at, source) fixes the order fully.
        sql.push_str(" ORDER BY provider, account_id, window_minutes, scope, observed_at, source");

        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(args))?;
        let histories = self.plan_histories()?;
        let mut out: Vec<MeterSeries> = Vec::new();
        while let Some(r) = rows.next()? {
            let provider = parse_provider(&r.get::<_, String>(0)?);
            let account_id: Option<String> = r.get(1)?;
            let minutes = r.get::<_, i64>(2)? as u64;
            let scope: String = r.get(3)?;
            let plan: Option<String> = r.get(7)?;
            let observed_ms: i64 = r.get(6)?;
            let used_percent: f64 = r.get(4)?;
            let period = account_id
                .as_ref()
                .and_then(|id| histories.get(&(provider, id.clone())))
                .and_then(|h| crate::plans::period_at(h, observed_ms));
            let point = MeterPoint {
                plan: period.map(|p| p.plan.clone()).or_else(|| plan.clone()),
                plan_since: period.map(|p| p.since),
                observed_at: from_ms(observed_ms),
                used_percent,
                resets_at: tracti_model::effective_reset_ms(
                    used_percent,
                    observed_ms,
                    r.get(5)?,
                    minutes,
                )
                .map(from_ms),
                source: r.get(8)?,
                machine: r.get(9)?,
            };
            let same = out.last().is_some_and(|s| {
                s.provider == provider
                    && s.account_id == account_id
                    && s.window_minutes == minutes
                    && s.scope == scope
            });
            if !same {
                out.push(MeterSeries {
                    provider,
                    account_id,
                    window: WindowKind::from_minutes(minutes),
                    window_minutes: minutes,
                    scope,
                    plan: None,
                    points: Vec::new(),
                    periods: Vec::new(),
                });
            }
            let s = out.last_mut().expect("pushed above");
            if plan.is_some() {
                s.plan = plan;
            }
            s.points.push(point);
        }
        for s in &mut out {
            s.periods = window_instances(&s.points, s.window_minutes)
                .into_iter()
                .map(|i| i.period)
                .collect();
            if let Some(h) = s
                .account_id
                .as_ref()
                .and_then(|id| histories.get(&(s.provider, id.clone())))
            {
                for period in &mut s.periods {
                    if let Some(next) = h.iter().skip(1).find(|p| p.since > period.last_observed)
                        && period.resets_at.is_some_and(|r| r > next.since)
                        && period.superseded_at.is_none()
                    {
                        period.superseded_at = Some(next.since);
                    }
                }
            }
        }
        Ok(out)
    }
}

/// One window instance of a meter and the readings in it.
#[derive(Debug, Clone, PartialEq)]
pub struct Instance {
    pub period: MeterPeriod,
    /// Indices into the points passed to [`window_instances`], in
    /// observation order.
    pub points: Vec<usize>,
}

impl Instance {
    /// The readings of this instance, oldest first.
    pub fn readings<'a>(
        &'a self,
        points: &'a [MeterPoint],
    ) -> impl Iterator<Item = &'a MeterPoint> {
        self.points.iter().map(move |&i| &points[i])
    }

    /// Whether `t` falls inside this instance's nominal span
    /// (`start` ≤ t < `resets_at`); false when the span is unknown.
    pub fn covers(&self, t: DateTime<Utc>) -> bool {
        matches!((self.period.start, self.period.resets_at), (Some(s), Some(r)) if s <= t && t < r)
    }
}

/// Group one meter's readings (oldest first) into the instances of its
/// window, oldest first.
///
/// Readings whose `resets_at` lie within [`RESET_TOLERANCE_SECS`] of each
/// other are one instance (Claude jitters the reset by microseconds, Codex
/// by up to ~15 s; distinct instances are at least an hour apart). Grouping
/// is by reset time, not by observation order, so a stale reading of an
/// old window (logged after it reset) still joins that window. A reading
/// without a reset time joins the latest instance whose span covers it;
/// otherwise consecutive such readings no more than one window length apart
/// form an instance with an unknown span.
pub fn window_instances(points: &[MeterPoint], window_minutes: u64) -> Vec<Instance> {
    let mut out = Vec::new();
    let mut offset = 0;
    for group in points.chunk_by(|a, b| a.plan_since == b.plan_since) {
        for mut instance in period_instances(group, window_minutes) {
            for i in &mut instance.points {
                *i += offset;
            }
            out.push(instance);
        }
        offset += group.len();
    }
    out
}

fn period_instances(points: &[MeterPoint], window_minutes: u64) -> Vec<Instance> {
    let window = Duration::minutes(window_minutes as i64);
    let tol = Duration::seconds(RESET_TOLERANCE_SECS);

    // Cluster the readings that carry a reset time.
    let mut with_reset: Vec<usize> = (0..points.len())
        .filter(|&i| points[i].resets_at.is_some())
        .collect();
    with_reset.sort_by_key(|&i| (points[i].resets_at, points[i].observed_at, i));
    let mut clusters: Vec<(DateTime<Utc>, Vec<usize>)> = Vec::new();
    for i in with_reset {
        let r = points[i].resets_at.expect("filtered");
        match clusters.last_mut() {
            Some((last, members)) if r - *last <= tol => {
                *last = r;
                members.push(i);
            }
            _ => clusters.push((r, vec![i])),
        }
    }
    let mut out: Vec<Instance> = clusters
        .into_iter()
        .map(|(resets_at, mut members)| {
            members.sort_unstable();
            Instance {
                period: MeterPeriod {
                    start: Some(resets_at - window),
                    resets_at: Some(resets_at),
                    superseded_at: None,
                    first_observed: DateTime::<Utc>::MIN_UTC,
                    last_observed: DateTime::<Utc>::MIN_UTC,
                    last_percent: 0.0,
                    peak_percent: 0.0,
                    readings: 0,
                },
                points: members,
            }
        })
        .collect();

    // Readings without a reset time.
    let mut orphans: Vec<Vec<usize>> = Vec::new();
    let mut last_orphan: Option<DateTime<Utc>> = None;
    for (i, p) in points
        .iter()
        .enumerate()
        .filter(|(_, p)| p.resets_at.is_none())
    {
        if let Some(inst) = out.iter_mut().rev().find(|x| x.covers(p.observed_at)) {
            inst.points.push(i);
            inst.points.sort_unstable();
            continue;
        }
        match (orphans.last_mut(), last_orphan) {
            (Some(g), Some(t)) if p.observed_at - t <= window => g.push(i),
            _ => orphans.push(vec![i]),
        }
        last_orphan = Some(p.observed_at);
    }
    out.extend(orphans.into_iter().map(|members| Instance {
        period: MeterPeriod {
            start: None,
            resets_at: None,
            superseded_at: None,
            first_observed: DateTime::<Utc>::MIN_UTC,
            last_observed: DateTime::<Utc>::MIN_UTC,
            last_percent: 0.0,
            peak_percent: 0.0,
            readings: 0,
        },
        points: members,
    }));

    for inst in &mut out {
        let first = &points[inst.points[0]];
        let last = &points[*inst.points.last().expect("non-empty")];
        let p = &mut inst.period;
        p.first_observed = first.observed_at;
        p.last_observed = last.observed_at;
        p.last_percent = last.used_percent;
        p.peak_percent = inst
            .points
            .iter()
            .map(|&i| points[i].used_percent)
            .fold(f64::MIN, f64::max);
        p.readings = inst.points.len();
    }
    out.sort_by_key(|i| i.period.start.unwrap_or(i.period.first_observed));

    // A window that a later one replaced before its reset time ended early.
    for k in 0..out.len().saturating_sub(1) {
        let (Some(start), Some(resets)) = (out[k].period.start, out[k].period.resets_at) else {
            continue;
        };
        let next = out[k + 1..].iter().find_map(|x| x.period.start);
        if let Some(n) = next.filter(|&n| n > start && n < resets) {
            out[k].period.superseded_at = Some(n);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracti_model::{MeterReading, Provider};

    fn t(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn pt(observed: &str, used: f64, resets: Option<&str>) -> MeterPoint {
        MeterPoint {
            plan: None,
            plan_since: None,
            observed_at: t(observed),
            used_percent: used,
            resets_at: resets.map(t),
            source: "test".into(),
            machine: "m".into(),
        }
    }

    #[test]
    fn jittered_resets_are_one_instance_and_a_reset_starts_another() {
        let pts = vec![
            pt(
                "2026-12-01T02:00:00Z",
                10.0,
                Some("2026-12-01T06:00:00.019903Z"),
            ),
            pt(
                "2026-12-01T03:00:00Z",
                20.0,
                Some("2026-12-01T06:00:00.020055Z"),
            ),
            pt("2026-12-01T04:00:00Z", 30.0, Some("2026-12-01T06:00:13Z")),
            // Stale snapshot of the first window, logged after it reset.
            pt("2026-12-01T07:30:00Z", 31.0, Some("2026-12-01T06:00:00Z")),
            pt("2026-12-01T08:00:00Z", 5.0, Some("2026-12-01T12:00:00Z")),
            pt("2026-12-01T09:00:00Z", 8.0, None),
        ];
        let inst = window_instances(&pts, 300);
        assert_eq!(inst.len(), 2);
        assert_eq!(inst[0].points, vec![0, 1, 2, 3]);
        assert_eq!(inst[0].period.peak_percent, 31.0);
        assert_eq!(inst[0].period.last_percent, 31.0);
        assert_eq!(inst[0].period.start, Some(t("2026-12-01T01:00:13Z")));
        assert_eq!(
            inst[1].points,
            vec![4, 5],
            "no-reset reading joins the covering window"
        );
        assert_eq!(inst[1].period.last_percent, 8.0);
        assert_eq!(inst[1].period.superseded_at, None);
        assert_eq!(inst[0].period.superseded_at, None);
    }

    #[test]
    fn early_reset_supersedes_and_orphans_group() {
        let pts = vec![
            pt("2026-12-01T10:00:00Z", 40.0, Some("2026-12-08T00:00:00Z")),
            // The provider re-anchored the weekly window a day later.
            pt("2026-12-02T10:00:00Z", 1.0, Some("2026-12-09T09:00:00Z")),
            pt("2026-12-20T10:00:00Z", 3.0, None),
            pt("2026-12-20T11:00:00Z", 4.0, None),
        ];
        let inst = window_instances(&pts, 10080);
        assert_eq!(inst.len(), 3);
        assert_eq!(
            inst[0].period.superseded_at,
            Some(t("2026-12-02T09:00:00Z"))
        );
        assert_eq!(inst[2].period.start, None);
        assert_eq!(inst[2].points, vec![2, 3]);
    }

    #[test]
    fn series_are_filtered_grouped_and_ordered() {
        let mut s = Store::open_in_memory().unwrap();
        let r = |acct: &str, scope: &str, minutes: u64, at: &str, used: f64| MeterReading {
            provider: Provider::Claude,
            account_id: Some(acct.into()),
            window_minutes: minutes,
            scope: scope.into(),
            used_percent: used,
            resets_at: Some(t("2026-12-08T00:00:00Z")),
            observed_at: t(at),
            plan: Some("max".into()),
            source: "claude_oauth_usage".into(),
        };
        s.tx(|tx| {
            tx.insert_meter(&r("A", "", 10080, "2026-12-02T10:00:00Z", 20.0), "m")?;
            tx.insert_meter(&r("A", "", 10080, "2026-12-02T09:00:00Z", 10.0), "m")?;
            tx.insert_meter(&r("A", "model:x", 10080, "2026-12-02T09:00:00Z", 5.0), "m")?;
            tx.insert_meter(&r("B", "", 10080, "2026-12-02T09:00:00Z", 7.0), "m")?;
            tx.insert_meter(&r("A", "", 10080, "2026-12-03T09:00:00Z", 30.0), "m")?;
            Ok(())
        })
        .unwrap();
        let all = s.meter_series(&MeterHistoryQuery::default()).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].scope, "");
        assert_eq!(all[0].points.len(), 3);
        assert_eq!(all[0].points[0].used_percent, 10.0, "oldest first");
        assert_eq!(all[0].periods.len(), 1);
        assert_eq!(all[0].periods[0].peak_percent, 30.0);
        assert_eq!(all[0].plan.as_deref(), Some("max"));

        let q = MeterHistoryQuery {
            account_id: Some("A".into()),
            scope: Some(String::new()),
            from: Some(t("2026-12-02T09:30:00Z")),
            to: Some(t("2026-12-03T09:00:00Z")),
            ..Default::default()
        };
        let one = s.meter_series(&q).unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].points.len(), 1);
        assert_eq!(one[0].points[0].used_percent, 20.0);
    }
}
