//! The usage tree: account → project → session → child sessions.
//!
//! Usage rolls up: every node's totals include its children, except misc
//! nodes. Allocations (optional limits) hang on nodes of this same tree.
//!
//! Each metered quota pool gets its own `misc` child, sorted after the
//! projects. It estimates plan usage that local logs do not explain
//! over the tree's range. It has no
//! tokens, cost or requests, and its estimated $ ([`PlanShare::est_cost_usd`])
//! is never added to any total: account and root totals are measured local
//! usage only.

use crate::ids::NodeId;
use crate::misc::Confidence;
use crate::tokens::{Cost, TokenCounts};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TreeNodeKind {
    Root,
    Account,
    Project,
    Machine,
    Session,
    Misc,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TreeNode {
    /// Absent only for the synthetic root.
    pub id: Option<NodeId>,
    pub kind: TreeNodeKind,
    pub label: String,
    /// Totals for this node *including* all descendants (misc nodes
    /// excepted: they are zero and never summed).
    pub tokens: TokenCounts,
    pub cost: Cost,
    pub requests: u64,
    pub last_at: Option<DateTime<Utc>>,
    pub children: Vec<TreeNode>,
    /// Plan usage over the range: on account nodes the plan % used, on
    /// misc nodes also the misc estimate. Absent on other nodes and on
    /// accounts without plan meter readings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<PlanShare>,
}

/// One account's usage of a single quota pool over the tree's range.
///
/// `used_percent` is the meter's rise within the range, summed over the
/// window instances the range touches (a reset starts a new instance). In
/// each instance the rise is measured from the last reading before the
/// range start; from 0 when the instance started inside the range; else
/// from the first reading in the range (usage before that reading is not
/// counted, so a range starting mid-window without an earlier reading is
/// an underestimate).
///
/// On misc nodes: misc = `used_percent − factor × local_cost_usd`, never
/// below 0, with the band from the factor's low/high ends.
/// `local_cost_usd` is the pool's API-equivalent cost (all machines)
/// over the stretches the readings measured, so both terms cover the same
/// time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PlanShare {
    /// Quota scope of the meter, including `group:3p` for Claude/GPT.
    #[serde(default)]
    pub scope: String,
    /// Unidentified or unpriced usage prevents a reliable estimate.
    #[serde(default)]
    pub incomplete: bool,
    /// The meter used: the weekly window (10080), else the 5-hour one (300).
    pub window_minutes: u64,
    /// Plan % used over the range; `None` when no reading falls in it.
    pub used_percent: Option<f64>,
    /// Readings of the meter in the range.
    #[serde(default)]
    pub readings: u32,
    /// Window instances with readings in the range.
    #[serde(default)]
    pub windows: u32,
    /// The measured stretch: from the baseline of the first window
    /// instance to the last reading in the range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_from: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_to: Option<DateTime<Utc>>,
    /// Misc nodes: local API-equivalent cost over the measured stretches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_cost_usd: Option<f64>,
    /// Misc nodes: the account's factor (plan % per USD) for this window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent_per_usd: Option<f64>,
    /// Misc nodes: plan % not explained by local usage; `None` without a
    /// calibration or without readings in the range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub misc_percent: Option<f64>,
    /// Misc at the high end of the factor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub misc_low: Option<f64>,
    /// Misc at the low end of the factor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub misc_high: Option<f64>,
    /// Misc nodes: misc in API-equivalent USD (`misc_percent ÷ factor`).
    /// An estimate, never added to any total.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub est_cost_usd: Option<f64>,
    /// Misc nodes: how far to trust the estimate (`none` without a
    /// calibration or readings). Absent on account nodes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<Confidence>,
}

/// `GET /v1/tree`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TreeQuery {
    /// Restrict to the subtree under this node (account or project).
    pub root: Option<NodeId>,
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
    /// Levels below the root to return (absent: all).
    pub depth: Option<usize>,
}
