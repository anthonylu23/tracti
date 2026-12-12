//! Plan meters over time: history and pace forecasts (`GET /v1/meters/history`,
//! `GET /v1/forecast`).
//!
//! A meter is one (provider, account, window length, scope). The scope is
//! empty for the plan-wide window; providers also report narrower limits
//! and shares of the same window:
//!
//! | Scope              | Meaning                                                    |
//! |--------------------|------------------------------------------------------------|
//! | `""`               | The plan-wide window (Claude `seven_day`, Codex primary).  |
//! | `group:3p`        | Antigravity's Claude/GPT pool. Gemini has scope `""`. |
//! | `model:<name>`     | A model-scoped limit (Claude `limits[]` `weekly_scoped`).  |
//! | `surface:<key>`    | A surface's share of the window, in % of the limit (Claude `seven_day_breakdown`: `claude_code`, `chat`, `cowork`, `other`). |

use crate::entity::WindowKind;
use crate::ids::Provider;
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Meters whose movements can be paired with local request costs. A
/// surface breakdown belongs to its parent pool and is never a second limit.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum QuotaPool {
    Plan,
    Gemini,
    ThirdParty,
}

impl QuotaPool {
    pub fn for_provider(provider: Provider) -> &'static [Self] {
        match provider {
            Provider::Antigravity => &[Self::Gemini, Self::ThirdParty],
            _ => &[Self::Plan],
        }
    }

    pub fn for_meter(provider: Provider, scope: &str) -> Option<Self> {
        Self::for_provider(provider)
            .iter()
            .copied()
            .find(|p| p.scope() == scope)
    }

    pub fn for_model(provider: Provider, model: &str) -> Option<Self> {
        if provider != Provider::Antigravity {
            return Some(Self::Plan);
        }
        // Model IDs may end in an effort level. Unknown enums and new
        // families must not silently become Gemini usage.
        let (family, _) = model.split_once('-')?;
        if family.eq_ignore_ascii_case("gemini") {
            Some(Self::Gemini)
        } else if family.eq_ignore_ascii_case("claude") || family.eq_ignore_ascii_case("gpt") {
            Some(Self::ThirdParty)
        } else {
            None
        }
    }

    pub fn scope(self) -> &'static str {
        match self {
            Self::Plan | Self::Gemini => "",
            Self::ThirdParty => "group:3p",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Gemini => "Gemini",
            Self::ThirdParty => "Claude/GPT",
        }
    }
}

/// `GET /v1/meters/history`: readings of the matching meters.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MeterHistoryQuery {
    pub provider: Option<Provider>,
    pub account_id: Option<String>,
    /// Only windows of this length (300 = 5 hours, 10080 = weekly).
    pub window_minutes: Option<u64>,
    /// Only this scope (`""` for the plan-wide window). Absent: every scope.
    pub scope: Option<String>,
    /// Inclusive start of `observed_at`; unbounded when absent.
    pub from: Option<DateTime<Utc>>,
    /// Exclusive end of `observed_at`; unbounded when absent.
    pub to: Option<DateTime<Utc>>,
}

/// One reading in a meter's history.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MeterPoint {
    /// Resolved label and first observation of this subscription period.
    #[serde(default)]
    pub plan: Option<String>,
    #[serde(default)]
    pub plan_since: Option<DateTime<Utc>>,
    pub observed_at: DateTime<Utc>,
    /// 0–100.
    pub used_percent: f64,
    pub resets_at: Option<DateTime<Utc>>,
    pub source: String,
    pub machine: String,
}

/// The readings of one meter, oldest first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MeterSeries {
    pub provider: Provider,
    pub account_id: Option<String>,
    pub window: WindowKind,
    pub window_minutes: u64,
    #[serde(default)]
    pub scope: String,
    pub plan: Option<String>,
    pub points: Vec<MeterPoint>,
    /// The window instances these readings fall into, oldest first (see
    /// [`MeterPeriod`]). Computed from `points` only, so a period cut by
    /// the query range covers just the readings inside it.
    #[serde(default)]
    pub periods: Vec<MeterPeriod>,
}

/// One instance of a meter's window: the readings that share a reset time.
///
/// Readings whose `resets_at` lie within [`RESET_TOLERANCE_SECS`] of each
/// other belong to the same instance (providers jitter the reset time by
/// microseconds to seconds between readings). A reading without a reset
/// time joins the instance whose span contains it, else an instance with
/// no `start` or `resets_at` shared with its neighbours.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MeterPeriod {
    /// `resets_at` minus the window length.
    pub start: Option<DateTime<Utc>>,
    /// The latest reset time reported for the instance.
    pub resets_at: Option<DateTime<Utc>>,
    /// A later instance started before this one's `resets_at` (the provider
    /// reset or re-anchored the window early), so this one ended then.
    #[serde(default)]
    pub superseded_at: Option<DateTime<Utc>>,
    pub first_observed: DateTime<Utc>,
    pub last_observed: DateTime<Utc>,
    /// The reading observed last, 0–100.
    pub last_percent: f64,
    /// The highest reading, 0–100.
    pub peak_percent: f64,
    pub readings: usize,
}

/// Reset times this close together (seconds) belong to one window instance.
pub const RESET_TOLERANCE_SECS: i64 = 120;

/// The reset time of a reading as it places the reading in a window
/// instance (all times Unix ms): `None` for a window that has not started.
///
/// While a window is idle, Codex reports 0% with a reset one full window
/// after the observation, a new phantom reset on every poll. Such a reading
/// belongs to no instance, so it reads as having no reset time. A started
/// window at 0% resets less than a window after the observation (the
/// tolerance absorbs the provider's jitter).
pub fn effective_reset_ms(
    used_percent: f64,
    observed_at_ms: i64,
    resets_at_ms: Option<i64>,
    window_minutes: u64,
) -> Option<i64> {
    let r = resets_at_ms?;
    let window_ms = window_minutes as i64 * 60_000;
    let idle = used_percent <= 0.0 && r - observed_at_ms >= window_ms - RESET_TOLERANCE_SECS * 1000;
    (!idle).then_some(r)
}

#[cfg(test)]
mod idle_tests {
    use super::*;

    #[test]
    fn idle_windows_have_no_reset() {
        let h = 3_600_000;
        // Codex, idle: 0% and a reset a full window (±jitter) away.
        assert_eq!(effective_reset_ms(0.0, 0, Some(5 * h + 1000), 300), None);
        assert_eq!(effective_reset_ms(0.0, 0, Some(5 * h - 60_000), 300), None);
        // A started window, even at 0%.
        assert_eq!(effective_reset_ms(0.0, 0, Some(4 * h), 300), Some(4 * h));
        // Any use means a started window.
        assert_eq!(effective_reset_ms(1.0, 0, Some(5 * h), 300), Some(5 * h));
        assert_eq!(effective_reset_ms(0.0, 0, None, 300), None);
    }
}

/// `GET /v1/forecast`: pace of each current plan window.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ForecastQuery {
    pub provider: Option<Provider>,
    pub account_id: Option<String>,
}

/// How a forecast's burn rate was estimated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ForecastBasis {
    /// From the trend of recent meter readings.
    Readings,
    /// From the average rate since the window started.
    WindowAverage,
    /// Not enough data to estimate a rate.
    Insufficient,
}

/// Where one plan window is headed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WindowForecast {
    pub provider: Provider,
    pub account_id: Option<String>,
    pub window: WindowKind,
    pub window_minutes: u64,
    #[serde(default)]
    pub scope: String,
    pub plan: Option<String>,
    /// Latest reading, 0–100.
    pub used_percent: f64,
    pub observed_at: DateTime<Utc>,
    pub resets_at: Option<DateTime<Utc>>,
    /// `resets_at` minus the window length.
    pub window_start: Option<DateTime<Utc>>,
    /// Share of the window elapsed at `observed_at` (0–1).
    pub elapsed_fraction: Option<f64>,
    /// Used share relative to an even pace: 1.0 is on pace, 2.0 twice as fast.
    pub pace: Option<f64>,
    /// Estimated burn rate, percentage points per hour.
    pub rate_percent_per_hour: Option<f64>,
    /// Projected use when the window resets, extrapolating the rate from
    /// `observed_at` (may exceed 100).
    pub projected_at_reset: Option<f64>,
    /// When the window reaches 100% at the current rate, if before it resets.
    /// At or before `observed_at` when the window is already used up: then
    /// it is the first reading at 100% in this window instance.
    pub runs_out_at: Option<DateTime<Utc>>,
    pub basis: ForecastBasis,
    /// The latest reading belongs to a window that has already reset: its
    /// `used_percent` is the old window's, current use is unknown, and no
    /// pace, rate or projection is given.
    #[serde(default)]
    pub stale: bool,
    /// Readings of the current window instance behind the forecast.
    #[serde(default)]
    pub readings: usize,
}

/// `GET /v1/resets`: when each plan window resets next, and the resets
/// that came early (unscheduled or bonus resets) within a range.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ResetsQuery {
    pub provider: Option<Provider>,
    pub account_id: Option<String>,
    /// Inclusive start of the range searched for unscheduled resets;
    /// unbounded when absent.
    pub from: Option<DateTime<Utc>>,
    /// Exclusive end of that range; unbounded when absent.
    pub to: Option<DateTime<Utc>>,
}

/// Answer of [`ResetsQuery`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Resets {
    /// One per meter (plan-wide windows and model-scoped limits; surface
    /// shares reset with their window), soonest first.
    pub upcoming: Vec<UpcomingReset>,
    /// Windows that ended before their scheduled reset, newest first.
    pub unscheduled: Vec<UnscheduledReset>,
}

/// What is known about a window's next reset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResetState {
    /// The window resets at `resets_at`.
    Scheduled,
    /// The window has not started (idle): it starts at the next use and
    /// resets one window length later.
    NotStarted,
    /// `resets_at` has passed: the window has reset and no reading of the
    /// new one has been seen.
    Passed,
    /// The latest reading carries no reset time.
    Unknown,
}

/// The next reset of one meter, from its latest reading.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UpcomingReset {
    pub provider: Provider,
    pub account_id: Option<String>,
    pub window: WindowKind,
    pub window_minutes: u64,
    #[serde(default)]
    pub scope: String,
    pub plan: Option<String>,
    pub state: ResetState,
    pub resets_at: Option<DateTime<Utc>>,
    /// The latest reading, 0–100: what the reset gives back.
    pub used_percent: f64,
    pub observed_at: DateTime<Utc>,
}

/// A used window that a new one replaced before its scheduled reset: the
/// provider reset the limit early (a bonus reset) or re-anchored it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UnscheduledReset {
    pub provider: Provider,
    pub account_id: Option<String>,
    pub window: WindowKind,
    pub window_minutes: u64,
    #[serde(default)]
    pub scope: String,
    pub plan: Option<String>,
    /// When the new window started: the reset happened at or before this,
    /// and after `before_observed`.
    pub reset_by: DateTime<Utc>,
    /// When the old window was due to reset.
    pub scheduled_at: DateTime<Utc>,
    /// The old window's highest reading before the reset, 0–100: what
    /// the reset gave back. `before_observed` is the latest reading at it.
    pub before_percent: f64,
    pub before_observed: DateTime<Utc>,
    /// The new window's first reading, 0–100.
    pub after_percent: f64,
    pub after_observed: DateTime<Utc>,
}

/// A window replaced at least this long (minutes) before its reset time
/// counts as an unscheduled reset; less is the provider's jitter or
/// rounding.
pub const UNSCHEDULED_MIN_EARLY_MINUTES: i64 = 10;
