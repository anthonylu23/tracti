//! Allocations: optional limits on nodes of the usage tree
//! (`GET/PUT/DELETE /v1/allocations`, `GET /v1/check`).
//!
//! An allocation limits a node (account, project, machine, session, …)
//! over a window, either in API-equivalent USD (exact, from local logs) or
//! in plan percent (converted with the learned factor, see
//! [`crate::misc::Calibration`]). Limits are track-and-warn: nothing is
//! blocked. No allocation is the default everywhere.
//!
//! Allocations are stored in the database and synchronized between
//! machines; the latest edit of a (node, window) wins.

use crate::ids::NodeId;
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The period an allocation applies to.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum AllocWindow {
    /// The account's current 5-hour plan window.
    FiveHour,
    /// The account's current weekly plan window (aligned to its reset).
    Weekly,
    /// The current local calendar day.
    Day,
    /// The current local calendar month.
    Month,
}

impl AllocWindow {
    pub const ALL: [AllocWindow; 4] = [
        AllocWindow::FiveHour,
        AllocWindow::Weekly,
        AllocWindow::Day,
        AllocWindow::Month,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            AllocWindow::FiveHour => "five_hour",
            AllocWindow::Weekly => "weekly",
            AllocWindow::Day => "day",
            AllocWindow::Month => "month",
        }
    }

    /// Period in a human-readable limit or confirmation.
    pub fn label(self) -> &'static str {
        match self {
            AllocWindow::FiveHour => "5-hour",
            AllocWindow::Weekly => "weekly",
            AllocWindow::Day => "daily",
            AllocWindow::Month => "monthly",
        }
    }
}

impl std::fmt::Display for AllocWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for AllocWindow {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        AllocWindow::ALL
            .into_iter()
            .find(|w| w.as_str() == s)
            .ok_or_else(|| format!("unknown window `{s}` (five_hour, weekly, day, month)"))
    }
}

/// How much a node may use per window.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Limit {
    /// API-equivalent USD.
    Usd(f64),
    /// Percent of the account's plan window (0–100).
    Percent(f64),
}

/// `$50` or `20%`: the form [`Limit`]'s `FromStr` reads back.
impl std::fmt::Display for Limit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Limit::Usd(v) => write!(f, "${v}"),
            Limit::Percent(v) => write!(f, "{v}%"),
        }
    }
}

/// Parses `$50`, `50` or `1,000` (USD) and `20%` (plan percent), with the
/// range checks the API applies (USD non-negative, percent 0–100). Whether
/// a percent limit suits a window is left to the API.
impl std::str::FromStr for Limit {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let t = s.trim();
        if t.is_empty() {
            return Err("give a limit: $50, 50 or 20%".into());
        }
        let (num, percent) = match t.strip_suffix('%') {
            Some(n) => (n.trim(), true),
            None => (t.strip_prefix('$').unwrap_or(t).trim(), false),
        };
        let v: f64 = num
            .replace(',', "")
            .parse()
            .ok()
            .filter(|v: &f64| v.is_finite())
            .ok_or_else(|| format!("`{t}` is not a limit: use $50, 50 or 20%"))?;
        if percent {
            if !(0.0..=100.0).contains(&v) {
                return Err("a percent limit must be between 0 and 100".into());
            }
            Ok(Limit::Percent(v))
        } else {
            if v < 0.0 {
                return Err("a USD limit must be a non-negative number".into());
            }
            Ok(Limit::Usd(v))
        }
    }
}

/// `PUT /v1/allocations` body: create or replace the allocation of
/// (`node`, `window`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AllocationInput {
    pub node: NodeId,
    pub window: AllocWindow,
    pub limit: Limit,
    /// Omitted or null keeps an existing note. A blank string clears it.
    pub note: Option<String>,
}

/// `DELETE /v1/allocations` query: the allocation to remove.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AllocationKey {
    pub node: NodeId,
    pub window: AllocWindow,
}

/// A stored allocation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Allocation {
    pub node: NodeId,
    pub window: AllocWindow,
    pub limit: Limit,
    pub note: Option<String>,
    pub updated_at: DateTime<Utc>,
    /// The machine the last edit was made on.
    pub updated_on: String,
}

/// `GET /v1/check`: is a node (or any of its ancestors) over its allocation?
///
/// The ancestors of a node are the nodes whose usage contains its usage,
/// nearest first:
///
/// | Node     | Checked                                                                    |
/// |----------|----------------------------------------------------------------------------|
/// | session  | the session, its parent sessions up to the root, the tags of its current launch (each with the tags above it) and its Rex pane, the root's project, its account, its machine, its provider |
/// | project  | the project, every account its usage is under, their providers             |
/// | tag      | the tag, the tags above it (`a/b` → `a`), every account its usage is under, their providers |
/// | pane     | the Rex pane, every account its usage is under, their providers            |
/// | account  | the account, its provider                                                  |
/// | misc     | the misc node, its account, its provider                                   |
/// | machine  | the machine                                                                |
/// | provider | the provider                                                               |
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CheckQuery {
    pub node: NodeId,
    /// UTC offset in seconds that aligns `day` and `month` windows to the
    /// caller's local calendar (0: UTC).
    #[serde(default)]
    pub tz_offset_secs: i32,
    /// Only the node's own allocations, not its ancestors'.
    #[serde(default)]
    pub own_only: bool,
}

impl CheckQuery {
    /// The node and its ancestors, with UTC calendar periods.
    pub fn new(node: NodeId) -> CheckQuery {
        CheckQuery {
            node,
            tz_offset_secs: 0,
            own_only: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AllocState {
    /// Under the warning threshold.
    Ok,
    /// Close to the limit.
    Warn,
    /// At or over the limit.
    Over,
    /// Usage cannot be compared with the limit (e.g. a percent limit
    /// without a calibration, or no plan window known).
    Unknown,
}

impl AllocState {
    /// A warning takes priority over an unknown result, and an unknown
    /// result must never be hidden by a pool that's under its limit.
    pub fn severity(self) -> u8 {
        match self {
            Self::Ok => 0,
            Self::Unknown => 1,
            Self::Warn => 2,
            Self::Over => 3,
        }
    }
}

/// How an allocation's window bounds were found.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WindowBasis {
    /// The account's current plan window, from its latest meter reading
    /// (`resets_at` minus the window length .. `resets_at`).
    Meter,
    /// No current meter reading: the last window length, up to now.
    #[default]
    Rolling,
    /// The local calendar day or month.
    Calendar,
}

/// Where `used_percent` came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PercentSource {
    /// The account's own meter reading: exact, and includes usage outside
    /// local logs (only for allocations on the account itself).
    Meter,
    /// Local cost converted with the account's learned factor (an estimate).
    Calibration,
    /// The misc estimate of the account's current plan window (allocations
    /// on misc nodes): the meter minus local usage converted with the
    /// factor.
    Misc,
}

/// One allocation evaluated against current usage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AllocationStatus {
    pub allocation: Allocation,
    /// Pool evaluated for a split quota. Absent on combined USD checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<crate::QuotaPool>,
    pub window_start: Option<DateTime<Utc>>,
    pub window_end: Option<DateTime<Utc>>,
    #[serde(default)]
    pub basis: WindowBasis,
    /// The account whose plan window (and plan percent) a `five_hour` or
    /// `weekly` allocation is measured against: the node itself for an
    /// account, else the account with most of the node's recent usage.
    #[serde(default)]
    pub account: Option<NodeId>,
    /// API-equivalent cost of the node's usage in the window.
    pub used_usd: f64,
    /// The node's usage in plan percent, where it can be estimated.
    pub used_percent: Option<f64>,
    #[serde(default)]
    pub percent_source: Option<PercentSource>,
    /// Used share of the limit (1.0 = at the limit), where comparable.
    pub fraction: Option<f64>,
    pub state: AllocState,
    /// Why the window or the comparison is approximate (or impossible).
    #[serde(default)]
    pub note: Option<String>,
}

impl AllocationStatus {
    /// Identify the quota pool and, for a provider-wide limit, its login.
    pub fn pool_label(&self) -> Option<String> {
        let label = self.pool?.label();
        if matches!(self.allocation.node, NodeId::Provider(_))
            && let Some(NodeId::Account { account_id, .. }) = &self.account
        {
            return Some(format!(
                "{label} · {}",
                account_id.chars().take(8).collect::<String>()
            ));
        }
        Some(label.to_owned())
    }

    pub fn labeled_node(&self, name: String) -> String {
        match self.pool_label() {
            Some(pool) => format!("{name} ({pool})"),
            None => name,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CheckResult {
    pub node: NodeId,
    /// The nodes checked, nearest first: the node, then its ancestors (see
    /// [`CheckQuery`]); only the node itself with `own_only`.
    #[serde(default)]
    pub chain: Vec<NodeId>,
    /// The worst state among `statuses` (`ok` when there are none).
    pub state: AllocState,
    /// Allocations on the node and each of its ancestors, nearest first.
    /// Split quotas have one result per reported or recently used pool,
    /// worst first.
    pub statuses: Vec<AllocationStatus>,
    /// Human-readable warnings for anything not `ok`.
    pub warnings: Vec<String>,
}

/// An allocation as it travels between machines; `limit: None` is a
/// deletion (kept so it wins over older copies elsewhere).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AllocationRecord {
    pub node: NodeId,
    pub window: AllocWindow,
    pub limit: Option<Limit>,
    pub note: Option<String>,
    pub updated_at: DateTime<Utc>,
    pub updated_on: String,
}

impl AllocationRecord {
    /// Return the stored allocation, or None for a deletion.
    pub fn into_live(self) -> Option<Allocation> {
        Some(Allocation {
            node: self.node,
            window: self.window,
            limit: self.limit?,
            note: self.note,
            updated_at: self.updated_at,
            updated_on: self.updated_on,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_parse_and_round_trip() {
        assert_eq!("$50".parse(), Ok(Limit::Usd(50.0)));
        assert_eq!(" 12.5 ".parse(), Ok(Limit::Usd(12.5)));
        assert_eq!("$1,000".parse(), Ok(Limit::Usd(1000.0)));
        assert_eq!("20%".parse(), Ok(Limit::Percent(20.0)));
        assert_eq!("7.5 %".parse(), Ok(Limit::Percent(7.5)));
        for bad in ["", "abc", "$", "%", "$20%", "-5", "120%", "inf", "NaN"] {
            assert!(bad.parse::<Limit>().is_err(), "{bad:?} parsed");
        }
        for l in [Limit::Usd(50.0), Limit::Usd(12.5), Limit::Percent(20.0)] {
            assert_eq!(l.to_string().parse(), Ok(l));
        }
        assert_eq!(Limit::Usd(50.0).to_string(), "$50");
        assert_eq!(Limit::Percent(20.0).to_string(), "20%");
    }
}
