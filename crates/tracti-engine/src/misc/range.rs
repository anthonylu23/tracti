//! Misc over an arbitrary time range: the `misc` nodes of the usage tree
//! (see [`tracti_model::PlanShare`]).
//!
//! The plan-wide meter of the account's weekly window is used (the 5-hour
//! window only when there is no weekly one). Its readings are grouped into
//! window instances as for the per-window estimate; in each instance with
//! readings in the range the meter's rise is measured from a baseline:
//!
//! - the last reading before the range start, if the instance has one;
//! - else 0 at the instance's start, if the instance started in the range;
//! - else the first reading in the range (the range starts mid-window and
//!   nothing was read before it: usage before that reading is missed).
//!
//! The rises are summed across resets, and so is the account's local cost
//! over the same stretches (baseline to the last reading in the range), so
//! that misc = `used − factor × cost` compares like with like.

use super::*;
use tracti_model::PlanShare;

const WEEK_MINUTES: u64 = 10080;
const FIVE_HOUR_MINUTES: u64 = 300;

/// A meter's use over a range.
#[derive(Debug, Clone, PartialEq, Default)]
pub(super) struct RangeUse {
    /// Summed rise; `None` without a reading in the range.
    pub used: Option<f64>,
    pub readings: u32,
    pub windows: u32,
    pub measured_from: Option<i64>,
    pub measured_to: Option<i64>,
    /// Local cost over the measured stretches.
    pub cost: f64,
    pub incomplete: bool,
}

/// The rise of the meter over `[from, to)` across `insts` (oldest first).
pub(super) fn range_use(insts: &[Instance], costs: &Costs, from: i64, to: i64) -> RangeUse {
    let mut out = RangeUse::default();
    let mut used = 0.0;
    // End of the previous measured stretch: stretches never overlap, even
    // when a window was re-anchored before the previous one's last reading.
    let mut prev_end = i64::MIN;
    for inst in insts {
        let inside: Vec<&Point> = inst
            .points
            .iter()
            .filter(|p| p.t >= from && p.t < to)
            .collect();
        let (Some(first), Some(last)) = (inside.first(), inside.last()) else {
            continue;
        };
        // (baseline %, cost counted after this time, shown start)
        let (base, after, shown) = match inst.points.iter().rfind(|p| p.t < from) {
            Some(p) => (p.used, p.t, p.t),
            None if inst.start >= from => (0.0, inst.start - 1, inst.start),
            None => (first.used, first.t, first.t),
        };
        let after = after.max(prev_end);
        used += (last.used - base).max(0.0);
        out.cost += costs.between(after, last.t);
        out.incomplete |= costs.incomplete(after, last.t);
        out.readings += inside.len() as u32;
        out.windows += 1;
        out.measured_from = out.measured_from.or(Some(shown.max(prev_end)));
        out.measured_to = Some(last.t);
        prev_end = last.t;
    }
    out.used = (out.readings > 0).then_some(used);
    out
}

impl Engine {
    /// The plan share of an account over `[from, to)`, with the misc
    /// estimate; `None` when the account has no plan-wide reading in or
    /// before the range.
    pub(crate) fn plan_share(
        &self,
        provider: Provider,
        account_id: &str,
        pool: QuotaPool,
        from: Option<DateTime<Utc>>,
        to: Option<DateTime<Utc>>,
    ) -> anyhow::Result<Option<PlanShare>> {
        self.plan_share_at(provider, account_id, pool, from, to, Utc::now())
    }

    pub(crate) fn plan_share_at(
        &self,
        provider: Provider,
        account_id: &str,
        pool: QuotaPool,
        from: Option<DateTime<Utc>>,
        to: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Option<PlanShare>> {
        let lo = from.map_or(i64::MIN, ms);
        let hi = to.map_or(i64::MAX, ms).min(ms(now) + 1);
        let mut history = self.store.plan_history(provider, account_id)?;
        history.retain(|p| p.since <= now);
        let last_change = history
            .iter()
            .skip(1)
            .rev()
            .find(|p| ms(p.since) < hi)
            .map(|p| ms(p.since));
        let mut window = None;
        for w in [WEEK_MINUTES, FIVE_HOUR_MINUTES] {
            let first = self
                .store
                .first_reading_ms(provider, account_id, w, pool.scope())?;
            if first.is_some_and(|f| f < hi) {
                window.get_or_insert(w);
                if let Some(at) = last_change
                    && !self
                        .store
                        .pool_readings(provider, account_id, w, pool.scope(), at)?
                        .iter()
                        .any(|r| r.scope == pool.scope() && r.observed_at < hi)
                {
                    continue;
                }
                window = Some(w);
                break;
            }
        }
        let Some(window_minutes) = window else {
            return Ok(None);
        };
        let window_ms = window_minutes as i64 * 60_000;
        let rows: Vec<ReadingRow> = self
            .store
            .pool_readings(
                provider,
                account_id,
                window_minutes,
                pool.scope(),
                lo.saturating_sub(window_ms),
            )?
            .into_iter()
            .filter(|r| r.scope == pool.scope() && r.observed_at < hi)
            .collect();
        let period = |t| {
            history
                .iter()
                .skip(1)
                .take_while(|p| ms(p.since) <= t)
                .count()
        };
        let insts: Vec<_> = rows
            .chunk_by(|a, b| period(a.observed_at) == period(b.observed_at))
            .flat_map(|group| instances(group, window_ms))
            .collect();
        let series = self.store.pool_costs(
            provider,
            account_id,
            pool,
            lo.saturating_sub(window_ms),
            hi.min(ms(now)),
        )?;
        let r = range_use(&insts, &Costs::from_pool(series), lo, hi);

        let cal = r
            .used
            .filter(|_| !r.incomplete)
            .filter(|_| {
                history.len() <= 1
                    || r.measured_from
                        .is_some_and(|t| period(t) == history.len() - 1)
            })
            .and_then(|_| {
                self.pool_calibration_at(provider, account_id, pool, window_minutes, now)
            });
        let used = r.used.unwrap_or(0.0);
        let misc_at = |f: f64| unexplained(used, f * r.cost);
        let misc = cal.as_ref().map(|c| misc_at(c.percent_per_usd));
        let (low, high) = match &cal {
            Some(c) => (Some(misc_at(c.high)), Some(misc_at(c.low))),
            None => (None, None),
        };
        let band = high.unwrap_or(0.0) - low.unwrap_or(0.0);
        Ok(Some(PlanShare {
            scope: pool.scope().to_owned(),
            incomplete: r.incomplete,
            window_minutes,
            used_percent: r.used,
            readings: r.readings,
            windows: r.windows,
            measured_from: r.measured_from.map(from_ms),
            measured_to: r.measured_to.map(from_ms),
            local_cost_usd: r.used.map(|_| r.cost),
            percent_per_usd: cal.as_ref().map(|c| c.percent_per_usd),
            misc_percent: misc,
            misc_low: low,
            misc_high: high,
            est_cost_usd: match (&cal, misc) {
                (Some(c), Some(m)) if c.percent_per_usd > 0.0 => Some(m / c.percent_per_usd),
                _ => None,
            },
            confidence: Some(confidence(cal.as_ref(), band, used, false)),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: i64 = 3_600_000;

    fn inst(start: i64, resets: i64, pts: &[(i64, f64)]) -> Instance {
        Instance {
            resets,
            start,
            points: pts.iter().map(|&(t, used)| Point { t, used }).collect(),
            plan: None,
        }
    }

    #[test]
    fn baselines_and_resets() {
        // Window 1: 0..100h, readings at 10h (10%), 50h (30%), 90h (50%).
        // Window 2: 100..200h, readings at 110h (5%), 150h (20%).
        let insts = vec![
            inst(
                0,
                100 * H,
                &[(10 * H, 10.0), (50 * H, 30.0), (90 * H, 50.0)],
            ),
            inst(100 * H, 200 * H, &[(110 * H, 5.0), (150 * H, 20.0)]),
        ];
        let costs = Costs::new(&[(20 * H, 1.0), (60 * H, 2.0), (120 * H, 4.0)]);
        // From 40h: window 1 rises 50 − 10 (baseline: the 10h reading),
        // window 2 from 0 (it started in the range).
        let r = range_use(&insts, &costs, 40 * H, 200 * H);
        assert_eq!(r.used, Some(60.0));
        assert_eq!((r.readings, r.windows), (4, 2));
        assert_eq!(r.measured_from, Some(10 * H));
        assert_eq!(r.measured_to, Some(150 * H));
        // Cost after the 10h baseline: $1 + $2 in window 1, $4 in window 2.
        assert!((r.cost - 7.0).abs() < 1e-9);

        // From 5h with nothing earlier in window 1 but its start before the
        // range: the first reading in the range is the baseline.
        let r = range_use(&insts, &costs, 5 * H, 60 * H);
        assert_eq!(r.used, Some(20.0));
        assert!((r.cost - 1.0).abs() < 1e-9, "{r:?}");

        // A range with no readings.
        let r = range_use(&insts, &costs, 91 * H, 109 * H);
        assert_eq!(r.used, None);
        assert_eq!(r.readings, 0);
    }
}
