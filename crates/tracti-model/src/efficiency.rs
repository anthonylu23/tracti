//! Efficiency stats (`GET /v1/efficiency`): cache use, subagent share and
//! model mix, grouped like `usage`.

use crate::ids::NodeId;
use crate::query::Dim;
use crate::tokens::{Cost, TokenCounts};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// `GET /v1/efficiency`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EfficiencyQuery {
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
    /// Dimensions to group by (`model` is reported as `models` instead).
    #[serde(default)]
    pub group_by: Vec<Dim>,
    /// Only usage under all of these nodes (as in `usage`).
    #[serde(default)]
    pub filter: Vec<NodeId>,
    /// Max rows (by cost, descending). Absent means all.
    pub limit: Option<usize>,
}

/// One model's part of a row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ModelShare {
    pub model: String,
    pub cost_usd: f64,
    /// Share of the row's cost (0–1).
    pub share: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EfficiencyRow {
    /// Dimension name → value, for each `group_by` dimension.
    pub key: BTreeMap<Dim, String>,
    pub tokens: TokenCounts,
    pub cost: Cost,
    pub requests: u64,
    /// Requests whose model has no known price (excluded from cost).
    #[serde(default)]
    pub unpriced_requests: u64,
    /// Requests whose cost includes cache tokens metered at the input rate.
    #[serde(default)]
    pub estimated_requests: u64,
    /// Cache reads / total prompt tokens.
    pub cache_hit_ratio: Option<f64>,
    /// What the prompt would have cost uncached, minus what it cost: every
    /// cache read and cache write billed at the model's input rate instead
    /// (same long-context tier). Negative when cache writes (billed above the
    /// input rate) outweigh the reads they enabled. Unpriced models add 0.
    pub cache_savings_usd: f64,
    /// Share of cost spent by subagent and continuation sessions (0–1).
    /// Children are attributed like `usage`: to their root session's
    /// project, and (grouping by session) to their root session.
    pub subagent_cost_share: Option<f64>,
    /// Output tokens per prompt token.
    pub output_ratio: Option<f64>,
    /// Cost per model, largest first.
    pub models: Vec<ModelShare>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EfficiencyTable {
    pub query: EfficiencyQuery,
    pub rows: Vec<EfficiencyRow>,
    pub total: EfficiencyRow,
}
