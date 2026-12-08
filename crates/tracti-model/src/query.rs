//! The flexible usage query that powers most views, scripts and tools.

use crate::ids::NodeId;
use crate::tokens::{Cost, TokenCounts};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

/// A dimension usage can be grouped by.
///
/// `tag` and `pane` come from the *launch in effect* of each request (see
/// [`crate::SessionLaunch`]): `""` means untagged, or no Rex pane. A
/// request counts under *each* tag of its launch, so rows grouped by tag
/// can sum to more than [`UsageTable::total`] (which counts it once).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Dim {
    Provider,
    Account,
    Machine,
    Project,
    Session,
    Model,
    Branch,
    /// A `TRACTI_TAG` tag of the launch in effect (`""`: untagged).
    Tag,
    /// The Rex pane (`REX_BLOCK`) of the launch in effect (`""`: none).
    Pane,
}

impl Dim {
    pub const ALL: [Dim; 9] = [
        Dim::Provider,
        Dim::Account,
        Dim::Machine,
        Dim::Project,
        Dim::Session,
        Dim::Model,
        Dim::Branch,
        Dim::Tag,
        Dim::Pane,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Dim::Provider => "provider",
            Dim::Account => "account",
            Dim::Machine => "machine",
            Dim::Project => "project",
            Dim::Session => "session",
            Dim::Model => "model",
            Dim::Branch => "branch",
            Dim::Tag => "tag",
            Dim::Pane => "pane",
        }
    }
}

impl fmt::Display for Dim {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Dim {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Dim::ALL
            .into_iter()
            .find(|d| d.as_str() == s)
            .ok_or_else(|| {
                let all: Vec<_> = Dim::ALL.iter().map(|d| d.as_str()).collect();
                format!(
                    "unknown dimension `{s}` (expected one of {})",
                    all.join(", ")
                )
            })
    }
}

/// Time bucketing for usage over time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Bucket {
    Hour,
    Day,
    Week,
}

impl FromStr for Bucket {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "hour" => Ok(Bucket::Hour),
            "day" => Ok(Bucket::Day),
            "week" => Ok(Bucket::Week),
            _ => Err(format!("unknown bucket `{s}` (hour, day, week)")),
        }
    }
}

/// `GET /v1/usage`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UsageQuery {
    /// Inclusive start; unbounded when absent.
    pub from: Option<DateTime<Utc>>,
    /// Exclusive end; unbounded when absent.
    pub to: Option<DateTime<Utc>>,
    /// Dimensions to group by, in output order. Empty means one total row.
    #[serde(default)]
    pub group_by: Vec<Dim>,
    /// Only usage under all of these nodes (AND across kinds, OR within a kind).
    #[serde(default)]
    pub filter: Vec<NodeId>,
    pub bucket: Option<Bucket>,
    /// UTC offset in seconds used to align day/week buckets to local time.
    #[serde(default)]
    pub tz_offset_secs: i32,
    /// Max rows (after sorting by cost, descending). Absent means all.
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UsageRow {
    /// Dimension name → value, for each `group_by` dimension.
    pub key: BTreeMap<Dim, String>,
    pub bucket_start: Option<DateTime<Utc>>,
    pub tokens: TokenCounts,
    pub cost: Cost,
    /// Requests counted in this row.
    pub requests: u64,
    /// Requests whose model had no price (excluded from `cost`).
    pub unpriced_requests: u64,
    /// Requests priced with an assumed rate (see `Cost::estimated`).
    #[serde(default)]
    pub estimated_requests: u64,
    /// The latest request counted in this row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_at: Option<DateTime<Utc>>,
    /// Distinct top-level sessions with requests in this row (a session's
    /// subagents and continuations count with it). Rows can share a
    /// session, so they do not sum to the total's count.
    #[serde(default)]
    pub sessions: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UsageTable {
    pub query: UsageQuery,
    pub rows: Vec<UsageRow>,
    /// Every request in the query once. When grouped by `tag` the rows can
    /// sum to more than this: a request counts under each of its tags.
    pub total: UsageRow,
    /// The Rex panes in the rows (grouped by `pane`) or in the filter,
    /// with their labels: display them with [`UsageTable::label`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub panes: Vec<PaneInfo>,
}

impl UsageTable {
    /// A display label for a key value of `d`, where the value is an id
    /// with a known name (a pane's Rex label).
    pub fn label(&self, d: Dim, value: &str) -> Option<&str> {
        match d {
            Dim::Pane => self
                .panes
                .iter()
                .find(|p| p.block == value)
                .and_then(|p| p.label.as_deref()),
            _ => None,
        }
    }
}

/// A Rex pane seen in session launches.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PaneInfo {
    /// The `REX_BLOCK` value (`pane:<block>` is its node id).
    pub block: String,
    /// The newest pane label seen in its launches (e.g. `cc:review`).
    pub label: Option<String>,
    /// The Rex session of its newest launch that names one.
    pub rex_session: Option<String>,
    /// The newest launch in this pane.
    pub last_launch: DateTime<Utc>,
}

/// `GET /v1/sessions`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SessionQuery {
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
    #[serde(default)]
    pub filter: Vec<NodeId>,
    /// Only sessions active within the last few minutes.
    #[serde(default)]
    pub live: bool,
    /// Include subagent/continuation sessions (default: top-level only).
    #[serde(default)]
    pub include_children: bool,
    pub limit: Option<usize>,
}
