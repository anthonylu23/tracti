//! The misc estimate and the learned cost → plan % calibration.
//!
//! **Calibration.** A plan meter moves when anything on the account uses
//! the plan; local logs know the API-equivalent cost of what ran on
//! tracked machines. Within one window instance, each stretch between
//! readings over which the meter rose by at least a few precision steps
//! (5 points for whole-percent readings, 2 points for 0.1 % readings) is a
//! sample: Δ% / Δ$ (local cost of the account on every machine over the
//! same stretch). The first stretch starts at the window start, where the
//! meter is 0. Stretches end exactly when the meter first shows the step,
//! so whole-percent rounding error does not accumulate.
//!
//! Untracked usage can only add to Δ%, never subtract, so the true factor
//! is at the low end of the samples. The fit is a weighted quantile:
//!
//! - against Claude's `surface:claude_code` share when it has enough
//!   samples (it excludes chat and cowork, so only untracked Claude Code
//!   inflates it): the median, with the IQR as the band;
//! - otherwise against the plan-wide meter: the 25th percentile, with the
//!   10th–50th percentiles as the band.
//!
//! Samples are pooled over past window instances (the factor is a property
//! of the plan, stable across windows) within a lookback (4 weeks for
//! short windows, 8 for weekly ones) and only from readings of the current
//! plan. Each is weighted by its Δ% (every observed percentage point gets
//! one vote) and by recency (14-day half-life), so the current window
//! dominates once it has data. Stretches with no local cost carry no
//! information about the factor and are skipped.
//!
//! Limitation: one factor per account and window length, although Opus,
//! Sonnet and GPT tiers may burn plan limits at different rates per USD.
//! A per-model fit would regress Δ% on the per-model-family Δ$ of each
//! stretch (non-negative least squares with an intercept for misc) once
//! there are enough stretches with different model mixes.
//!
//! **Misc** for a window instance: `used − factor × local cost`, both as
//! of the latest reading, never below 0; the band uses the factor's
//! high/low ends. With Claude surface shares, chat/cowork/other are misc
//! by definition and only the Claude Code share is compared with local
//! usage: `misc = others + max(0, claude_code − explained)`.
//!
//! **Misc over a range** (the usage tree's misc nodes) sums the meter's
//! rise over the window instances a range touches; see [`range`].

use crate::Engine;
use chrono::{DateTime, Utc};
use std::collections::BTreeMap;
use tracti_model::api::ApiResult;
use tracti_model::{
    ApiError, Calibration, Confidence, MiscEstimate, MiscQuery, Provider, QuotaPool, SurfaceShare,
};
use tracti_store::calib::ReadingRow;
use tracti_store::{from_ms, ms};

/// Readings whose `resets_at` differ by at most this belong to the same
/// window instance (the tolerance meter history uses too).
const SAME_WINDOW_MS: i64 = tracti_model::RESET_TOLERANCE_SECS * 1000;
const DAY_MS: i64 = 86_400_000;
/// Recency weighting of samples.
const HALF_LIFE_DAYS: f64 = 14.0;
/// Minimum evidence for a calibration.
const MIN_SAMPLES: usize = 3;
const MIN_TOTAL_USD: f64 = 0.5;
/// Stretches with less local cost than this say nothing about the factor.
const MIN_SAMPLE_USD: f64 = 0.01;
/// The surface whose share local usage explains.
const CODE_SCOPE: &str = "surface:claude_code";

fn lookback_ms(window_minutes: u64) -> i64 {
    if window_minutes >= 10080 {
        56 * DAY_MS
    } else {
        28 * DAY_MS
    }
}

fn internal(e: anyhow::Error) -> ApiError {
    ApiError::internal(format!("{e:#}"))
}

/// One reading of a meter within a window instance.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Point {
    t: i64,
    used: f64,
}

/// The readings of one meter in one window instance.
#[derive(Debug, Clone, PartialEq)]
struct Instance {
    resets: i64,
    /// `resets_at` minus the window length, but not before the previous
    /// instance's last reading (windows can reset early).
    start: i64,
    /// Oldest first, as a running maximum (a meter never goes down within
    /// a window; a lower reading is a stale copy from another session).
    points: Vec<Point>,
    plan: Option<String>,
}

impl Instance {
    fn last(&self) -> Point {
        *self.points.last().expect("instances are never empty")
    }
}

/// Group one meter's readings (any order) into window instances, oldest
/// first. Readings without a reset time, or taken after it, are dropped.
fn instances<'a>(rows: impl IntoIterator<Item = &'a ReadingRow>, window_ms: i64) -> Vec<Instance> {
    let mut rows: Vec<(i64, &ReadingRow)> = rows
        .into_iter()
        .filter_map(|r| r.resets_at.map(|x| (x, r)))
        .filter(|(x, r)| r.observed_at <= *x)
        .collect();
    rows.sort_by_key(|(x, r)| (*x, r.observed_at));
    // (earliest, latest reset time, readings)
    let mut groups: Vec<(i64, i64, Vec<&ReadingRow>)> = Vec::new();
    for (x, r) in rows {
        match groups.last_mut() {
            Some((_, last, g)) if x - *last <= SAME_WINDOW_MS => {
                *last = x;
                g.push(r);
            }
            _ => groups.push((x, x, vec![r])),
        }
    }
    let mut out: Vec<Instance> = Vec::new();
    for (earliest, resets, mut g) in groups {
        g.sort_by_key(|r| r.observed_at);
        let mut points = Vec::with_capacity(g.len());
        let mut max = 0f64;
        for r in &g {
            max = max.max(r.used_percent);
            points.push(Point {
                t: r.observed_at,
                used: max,
            });
        }
        let first = points[0].t;
        let prev_last = out.last().map_or(i64::MIN, |p: &Instance| p.last().t);
        let start = (earliest - window_ms).max(prev_last).min(first);
        out.push(Instance {
            resets,
            start,
            points,
            plan: g.last().and_then(|r| r.plan.clone()),
        });
    }
    out
}

/// An account's cumulative local cost over time.
struct Costs {
    ts: Vec<i64>,
    cum: Vec<f64>,
    gaps: Vec<i64>,
}

impl Costs {
    fn new(series: &[(i64, f64)]) -> Costs {
        let mut acc = 0.0;
        Costs {
            gaps: Vec::new(),
            ts: series.iter().map(|s| s.0).collect(),
            cum: series
                .iter()
                .map(|s| {
                    acc += s.1;
                    acc
                })
                .collect(),
        }
    }

    /// Cost of events at or before `t`.
    fn upto(&self, t: i64) -> f64 {
        match self.ts.partition_point(|&x| x <= t) {
            0 => 0.0,
            i => self.cum[i - 1],
        }
    }

    /// Cost of events in `(a, b]`.
    fn between(&self, a: i64, b: i64) -> f64 {
        (self.upto(b) - self.upto(a)).max(0.0)
    }

    fn from_pool(series: tracti_store::calib::PoolCosts) -> Self {
        Self {
            gaps: series.gaps,
            ..Self::new(&series.points)
        }
    }

    /// An unresolved model could belong to either pool. Exclude only
    /// stretches that include the uncertain request.
    fn incomplete(&self, a: i64, b: i64) -> bool {
        self.gaps
            .get(self.gaps.partition_point(|&t| t <= a))
            .is_some_and(|&t| t <= b)
    }

    /// Cost of an instance's window up to `t`.
    fn in_window(&self, inst: &Instance, t: i64) -> f64 {
        self.between(inst.start - 1, t)
    }
}

/// A stretch of one window instance: how far the meter moved and what
/// local usage cost over it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Sample {
    end: i64,
    pct: f64,
    usd: f64,
}

/// Precision of a meter's readings: whole percents or 0.1 %.
fn precision(rows: &[&ReadingRow]) -> f64 {
    if rows.iter().all(|r| r.used_percent.fract() == 0.0) {
        1.0
    } else {
        0.1
    }
}

/// The meter movement that makes a stretch: a few precision steps.
fn min_step(precision: f64) -> f64 {
    (5.0 * precision).max(2.0)
}

fn samples(inst: &Instance, costs: &Costs, step: f64) -> Vec<Sample> {
    let mut out = Vec::new();
    let (mut at, mut from) = (inst.start - 1, 0.0);
    for p in &inst.points {
        let d = p.used - from;
        if d >= step - 1e-9 {
            if !costs.incomplete(at, p.t) {
                out.push(Sample {
                    end: p.t,
                    pct: d,
                    usd: costs.between(at, p.t),
                });
            }
            (at, from) = (p.t, p.used);
        }
    }
    out
}

/// Weighted quantile with midpoint interpolation over `(value, weight)`
/// sorted by value.
fn quantile(sorted: &[(f64, f64)], q: f64) -> f64 {
    let total: f64 = sorted.iter().map(|s| s.1).sum();
    let mut acc = 0.0;
    let pos: Vec<f64> = sorted
        .iter()
        .map(|&(_, w)| {
            let p = (acc + w / 2.0) / total;
            acc += w;
            p
        })
        .collect();
    if q <= pos[0] {
        return sorted[0].0;
    }
    for i in 1..sorted.len() {
        if q <= pos[i] {
            let f = (q - pos[i - 1]) / (pos[i] - pos[i - 1]);
            return sorted[i - 1].0 + f * (sorted[i].0 - sorted[i - 1].0);
        }
    }
    sorted[sorted.len() - 1].0
}

/// Factor, low, high and sample count from samples, or `None` without
/// enough evidence. `qs` are the (low, estimate, high) quantiles.
fn fit(samples: &[Sample], now: i64, qs: (f64, f64, f64)) -> Option<(f64, f64, f64, usize)> {
    let used: Vec<&Sample> = samples.iter().filter(|s| s.usd >= MIN_SAMPLE_USD).collect();
    let usd: f64 = used.iter().map(|s| s.usd).sum();
    if used.len() < MIN_SAMPLES || usd < MIN_TOTAL_USD {
        return None;
    }
    let mut pts: Vec<(f64, f64)> = used
        .iter()
        .map(|s| {
            let age_days = (now - s.end).max(0) as f64 / DAY_MS as f64;
            (
                s.pct / s.usd,
                s.pct * 0.5f64.powf(age_days / HALF_LIFE_DAYS),
            )
        })
        .collect();
    pts.sort_by(|a, b| a.0.total_cmp(&b.0));
    Some((
        quantile(&pts, qs.1),
        quantile(&pts, qs.0),
        quantile(&pts, qs.2),
        used.len(),
    ))
}

/// Everything the misc estimate needs about one account's window length.
struct Analysis {
    pool: QuotaPool,
    /// Plan-wide window instances, oldest first.
    plan_wide: Vec<Instance>,
    /// Surface key (`claude_code`, `chat`, …) → its instances.
    surfaces: BTreeMap<String, Vec<Instance>>,
    costs: Costs,
    calibration: Option<Calibration>,
}

fn analyze(
    provider: Provider,
    pool: QuotaPool,
    account_id: &str,
    window_minutes: u64,
    rows: &[ReadingRow],
    costs: Costs,
    now: i64,
) -> Analysis {
    let window_ms = window_minutes as i64 * 60_000;
    let mut by_scope: BTreeMap<&str, Vec<&ReadingRow>> = BTreeMap::new();
    for r in rows {
        by_scope.entry(r.scope.as_str()).or_default().push(r);
    }
    let plan_rows = by_scope.get(pool.scope()).cloned().unwrap_or_default();
    let plan_wide = instances(plan_rows.iter().copied(), window_ms);
    let surfaces: BTreeMap<String, Vec<Instance>> = by_scope
        .iter()
        .filter_map(|(scope, rows)| {
            let key = scope.strip_prefix("surface:")?;
            Some((key.to_string(), instances(rows.iter().copied(), window_ms)))
        })
        .collect();

    // Fit relative to the latest data, so a meter that has been idle for a
    // while keeps its calibration.
    let latest = plan_wide.iter().map(|i| i.last().t).max();
    let reference = latest.map_or(now, |l| l.min(now));
    let plan = plan_wide.last().and_then(|i| i.plan.clone());
    let same_plan = |i: &Instance| match (&plan, &i.plan) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    };
    // With a Claude Code share, fit on it only: the plan-wide meter also
    // moves with chat and cowork, which local usage cannot explain.
    let (scope, insts, qs) = match surfaces.get("claude_code") {
        Some(i) => (CODE_SCOPE, i, (0.25, 0.5, 0.75)),
        None => (pool.scope(), &plan_wide, (0.10, 0.25, 0.5)),
    };
    let step = min_step(precision(
        by_scope.get(scope).map(Vec::as_slice).unwrap_or_default(),
    ));
    let mut s = Vec::new();
    let mut windows = 0;
    for i in insts {
        if i.last().t < reference - lookback_ms(window_minutes) || !same_plan(i) {
            continue;
        }
        let new = samples(i, &costs, step);
        windows += u32::from(new.iter().any(|s| s.usd >= MIN_SAMPLE_USD));
        s.extend(new);
    }
    let calibration = fit(&s, reference, qs).map(|(f, low, high, n)| Calibration {
        provider,
        account_id: account_id.to_string(),
        window_minutes,
        percent_per_usd: f,
        low,
        high,
        samples: n as u32,
        fitted_at: from_ms(now),
        scope: scope.to_string(),
        windows,
    });
    Analysis {
        pool,
        plan_wide,
        surfaces,
        costs,
        calibration,
    }
}

/// How far to trust a misc estimate: enough samples, and a band that is
/// narrow next to what was used (`band` is misc_high − misc_low).
fn confidence(cal: Option<&Calibration>, band: f64, used: f64, stale: bool) -> Confidence {
    let Some(c) = cal else {
        return Confidence::None;
    };
    let width = if used > 0.0 { band / used } else { 0.0 };
    let level = if c.samples >= 12 && width <= 0.15 {
        2
    } else if c.samples >= 6 && width <= 0.35 {
        1
    } else {
        0
    };
    match level - i32::from(stale) {
        2 => Confidence::High,
        1 => Confidence::Medium,
        _ => Confidence::Low,
    }
}

/// A fitted factor times its input can miss by a few units of floating
/// point precision. Avoid showing a nonzero misc charge for that residue.
fn unexplained(used: f64, explained: f64) -> f64 {
    let difference = used - explained;
    if difference > 8. * f64::EPSILON * used.abs().max(1.) {
        difference
    } else {
        0.
    }
}

impl Analysis {
    fn estimate(
        &self,
        provider: Provider,
        account_id: &str,
        window_minutes: u64,
        inst: &Instance,
        now: i64,
    ) -> MiscEstimate {
        let window_ms = window_minutes as i64 * 60_000;
        let last = inst.last();
        let used = last.used;
        let cost = self.costs.in_window(inst, last.t);
        let incomplete = self.costs.incomplete(inst.start - 1, last.t);
        let cal = self.calibration.as_ref().filter(|_| !incomplete);

        // The latest share of each surface in the same window instance.
        let mut surfaces: Vec<SurfaceShare> = self
            .surfaces
            .iter()
            .filter_map(|(key, insts)| {
                let i = insts
                    .iter()
                    .find(|i| (i.resets - inst.resets).abs() <= SAME_WINDOW_MS)?;
                Some(SurfaceShare {
                    surface: key.clone(),
                    percent: i.last().used,
                })
            })
            .collect();
        surfaces.sort_by_key(|s| (s.surface != "claude_code", s.surface.clone()));
        let code = surfaces
            .iter()
            .find(|s| s.surface == "claude_code")
            .map(|s| s.percent);
        let others = code.map(|_| {
            surfaces
                .iter()
                .filter(|s| s.surface != "claude_code")
                .map(|s| s.percent)
                .sum::<f64>()
        });

        // Misc for a factor: with surfaces, the other surfaces plus the
        // Claude Code share local usage does not explain.
        let misc_at = |f: f64| -> f64 {
            let explained = f * cost;
            match (code, others) {
                (Some(c), Some(o)) => (o + unexplained(c, explained)).min(used),
                _ => unexplained(used, explained),
            }
        };
        let explained = cal.map(|c| c.percent_per_usd * cost);
        let (misc_low, misc_high) = (cal.map(|c| misc_at(c.high)), cal.map(|c| misc_at(c.low)));
        let band = misc_high.unwrap_or(0.0) - misc_low.unwrap_or(0.0);
        // The current window, if its latest reading is old, may have moved
        // since (Codex readings only come while Codex runs).
        let current = self
            .plan_wide
            .last()
            .is_some_and(|l| l.resets == inst.resets);
        let stale = current && inst.resets > now && now - last.t > window_ms / 4;
        MiscEstimate {
            provider,
            scope: self.pool.scope().to_string(),
            incomplete,
            account_id: account_id.to_string(),
            window_minutes,
            window_start: Some(from_ms(inst.start)),
            resets_at: Some(from_ms(inst.resets)),
            used_percent: used,
            local_cost_usd: cost,
            calibration: cal.cloned(),
            explained_percent: explained,
            misc_percent: cal.map(|c| misc_at(c.percent_per_usd)),
            // Without a calibration the other surfaces are still a floor.
            misc_low: misc_low.or(others),
            misc_high,
            surfaces,
            confidence: confidence(cal, band, used, stale),
            plan: inst.plan.clone(),
            observed_at: Some(from_ms(last.t)),
            other_surfaces_percent: others,
            untracked_code_percent: match (code, explained) {
                (Some(c), Some(e)) => Some(unexplained(c, e)),
                _ => None,
            },
        }
    }
}

impl Engine {
    fn analyze_account(
        &self,
        provider: Provider,
        pool: QuotaPool,
        account_id: &str,
        window_minutes: u64,
        from: i64,
        now: i64,
    ) -> anyhow::Result<Analysis> {
        let history = self.store.plan_history(provider, account_id)?;
        let boundary = history
            .iter()
            .skip(1)
            .rev()
            .find(|p| ms(p.since) <= now)
            .map(|p| ms(p.since));
        let from = from.max(boundary.unwrap_or(i64::MIN));
        let mut rows =
            self.store
                .pool_readings(provider, account_id, window_minutes, pool.scope(), from)?;
        rows.retain(|r| r.observed_at <= now);
        let window_ms = window_minutes as i64 * 60_000;
        let cost_from = rows
            .iter()
            .filter_map(|r| r.resets_at)
            .min()
            .map_or(from, |r| r - window_ms)
            .min(from);
        let series = self.store.pool_costs(
            provider,
            account_id,
            pool,
            cost_from.max(boundary.unwrap_or(i64::MIN)),
            now,
        )?;
        Ok(analyze(
            provider,
            pool,
            account_id,
            window_minutes,
            &rows,
            Costs::from_pool(series),
            now,
        ))
    }

    pub(crate) fn misc_impl(&self, q: &MiscQuery) -> ApiResult<Vec<MiscEstimate>> {
        self.misc_at(q, Utc::now())
    }

    pub(crate) fn misc_at(
        &self,
        q: &MiscQuery,
        now: DateTime<Utc>,
    ) -> ApiResult<Vec<MiscEstimate>> {
        let now = ms(now);
        let mut out = Vec::new();
        for m in self.store.meters_at(now).map_err(internal)? {
            let Some(acct) = m.account_id.as_deref() else {
                continue;
            };
            let Some(pool) = QuotaPool::for_meter(m.provider, &m.scope) else {
                continue;
            };
            if q.provider.is_some_and(|p| p != m.provider)
                || q.account_id.as_deref().is_some_and(|a| a != acct)
                || q.window_minutes.is_some_and(|w| w != m.window_minutes)
            {
                continue;
            }
            let window_ms = m.window_minutes as i64 * 60_000;
            let latest = ms(m.observed_at).min(now);
            let span =
                lookback_ms(m.window_minutes).max((i64::from(q.past_windows) + 2) * window_ms);
            let history = self
                .store
                .plan_history(m.provider, acct)
                .map_err(internal)?;
            // Fit each requested historical period independently, including
            // a return to a tier previously used by this account.
            let ends = history
                .iter()
                .skip(1)
                .rev()
                .filter(|p| ms(p.since) <= now)
                .map(|p| ms(p.since) - 1);
            let mut left = q.past_windows as usize + 1;
            for end in std::iter::once(now).chain(ends) {
                if left == 0 || end < latest - span {
                    break;
                }
                let a = self
                    .analyze_account(m.provider, pool, acct, m.window_minutes, latest - span, end)
                    .map_err(internal)?;
                for inst in a.plan_wide.iter().rev().take(left) {
                    out.push(a.estimate(m.provider, acct, m.window_minutes, inst, end));
                    left -= 1;
                }
                if q.past_windows == 0 {
                    break;
                }
            }
        }
        Ok(out)
    }

    /// The learned plan-% per USD factor for an account's window, if there
    /// are enough readings to fit one. Allocations in percent use it.
    pub fn calibration(
        &self,
        provider: Provider,
        account_id: &str,
        window_minutes: u64,
    ) -> Option<Calibration> {
        self.calibration_at(provider, account_id, window_minutes, Utc::now())
    }

    pub(crate) fn calibration_at(
        &self,
        provider: Provider,
        account_id: &str,
        window_minutes: u64,
        now: DateTime<Utc>,
    ) -> Option<Calibration> {
        self.pool_calibration_at(
            provider,
            account_id,
            QuotaPool::for_provider(provider)[0],
            window_minutes,
            now,
        )
    }

    pub(crate) fn pool_calibration_at(
        &self,
        provider: Provider,
        account_id: &str,
        pool: QuotaPool,
        window_minutes: u64,
        now: DateTime<Utc>,
    ) -> Option<Calibration> {
        let now = ms(now);
        let latest = self
            .store
            .meters_at(now)
            .ok()?
            .into_iter()
            .filter(|m| {
                m.provider == provider
                    && m.account_id.as_deref() == Some(account_id)
                    && m.window_minutes == window_minutes
                    && m.scope == pool.scope()
            })
            .map(|m| ms(m.observed_at))
            .max()?
            .min(now);
        self.analyze_account(
            provider,
            pool,
            account_id,
            window_minutes,
            latest - lookback_ms(window_minutes),
            now,
        )
        .ok()?
        .calibration
    }
}

mod range;

#[cfg(test)]
mod tests;
