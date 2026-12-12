//! The misc estimate (`GET /v1/misc`): plan usage that local logs do not
//! explain (chat apps, cloud agents, untracked machines).
//!
//! Misc = plan % used − % explained by local usage, where local usage (its
//! API-equivalent cost) is converted to plan % with a factor learned per
//! account, quota pool and window ([`Calibration`]). It is an estimate and carries its
//! uncertainty.

use crate::ids::Provider;
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// `GET /v1/misc`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MiscQuery {
    pub provider: Option<Provider>,
    pub account_id: Option<String>,
    /// Only windows of this length (300 = 5 hours, 10080 = weekly).
    pub window_minutes: Option<u64>,
    /// Also estimate this many past windows (default 0: the current one only).
    #[serde(default)]
    pub past_windows: u32,
}

/// The learned conversion from local API-equivalent cost to plan %.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Calibration {
    pub provider: Provider,
    pub account_id: String,
    pub window_minutes: u64,
    /// Plan percentage points per USD of API-equivalent cost.
    pub percent_per_usd: f64,
    /// Plausible range of the factor.
    pub low: f64,
    pub high: f64,
    /// Intervals of readings the fit used.
    pub samples: u32,
    pub fitted_at: DateTime<Utc>,
    /// Meter used for the fit. The default scope is plan-wide or Gemini
    /// on Antigravity. `group:3p` covers Antigravity's Claude/GPT usage.
    /// Claude's weekly `surface:claude_code` excludes chat and cowork.
    #[serde(default)]
    pub scope: String,
    /// Window instances the samples came from.
    #[serde(default)]
    pub windows: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    /// No calibration or no readings: misc is unknown.
    None,
    Low,
    Medium,
    High,
}

/// A surface's share of a window, as the provider reports it (Claude
/// `seven_day_breakdown`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SurfaceShare {
    /// e.g. `claude_code`, `chat`, `cowork`, `other`.
    pub surface: String,
    /// Percentage points of the window's limit.
    pub percent: f64,
}

/// Misc for one window of one account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MiscEstimate {
    pub provider: Provider,
    pub account_id: String,
    /// Meter scope. Antigravity reports Gemini and Claude/GPT separately.
    #[serde(default)]
    pub scope: String,
    /// Some local requests could not be assigned to a priced quota pool.
    #[serde(default)]
    pub incomplete: bool,
    pub window_minutes: u64,
    pub window_start: Option<DateTime<Utc>>,
    pub resets_at: Option<DateTime<Utc>>,
    /// Plan % used (latest reading in the window).
    pub used_percent: f64,
    /// API-equivalent cost of local usage in the window (all machines).
    pub local_cost_usd: f64,
    pub calibration: Option<Calibration>,
    /// Plan % explained by local usage.
    pub explained_percent: Option<f64>,
    /// Plan % not explained by local usage (never below 0). `None` without
    /// a calibration.
    pub misc_percent: Option<f64>,
    /// Misc at the high end of the factor. Without a calibration but with
    /// surface shares, the non-Claude Code shares (a hard floor).
    pub misc_low: Option<f64>,
    /// Misc at the low end of the factor.
    pub misc_high: Option<f64>,
    /// Provider-reported shares of the window, when available.
    #[serde(default)]
    pub surfaces: Vec<SurfaceShare>,
    pub confidence: Confidence,
    /// Plan at the latest reading, when the source reports it.
    #[serde(default)]
    pub plan: Option<String>,
    /// When the latest reading was taken (`used_percent` and
    /// `local_cost_usd` are both as of this time).
    #[serde(default)]
    pub observed_at: Option<DateTime<Utc>>,
    /// With surfaces: the shares of surfaces other than Claude Code (chat,
    /// cowork, other), which are misc by definition.
    #[serde(default)]
    pub other_surfaces_percent: Option<f64>,
    /// With surfaces and a calibration: the Claude Code share not explained
    /// by local usage (cloud sessions, untracked machines). Misc is
    /// `other_surfaces_percent + untracked_code_percent`.
    #[serde(default)]
    pub untracked_code_percent: Option<f64>,
}
