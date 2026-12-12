//! Machine-to-machine synchronization (`tracti pull`).
//!
//! Every machine keeps its own store and scans its own logs. A machine that
//! wants to see the others pulls from each peer: it runs `tracti sync export`
//! there (over SSH), sends an [`ExportRequest`] on stdin and reads
//! [`SyncBatch`]es back, one JSON object per line.
//!
//! Every row in a store carries a revision (`rev`) assigned by the
//! transaction that last wrote it; the exporter pages through each table
//! with a `(rev, rowid)` keyset cursor ([`SyncCursor`]) and sends only the
//! rows of its own machine. Records carry stable keys, so receiving a row
//! twice is harmless: when the peer's database is new (a different
//! [`SyncBatch::db_id`] than the puller remembers), the exporter starts
//! over from the beginning.
//!
//! Batches carry raw token counts only; the puller prices them with its own
//! price book.

use crate::alloc::AllocationRecord;
use crate::entity::{Project, ResolveMethod};
use crate::ids::Provider;
use crate::ingest::{MeterReading, SessionLaunch, SessionObservation, UsageEvent};
use crate::system::SystemSample;
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Bumped on incompatible changes to [`SyncBatch`].
pub const SYNC_PROTOCOL: u32 = 4;

/// A position in one table: rows strictly after `(rev, rowid)` are new.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
pub struct RevPos {
    pub rev: i64,
    pub rowid: i64,
}

/// Where an agent is in each synchronized table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SyncCursor {
    #[serde(default)]
    pub events: RevPos,
    #[serde(default)]
    pub sessions: RevPos,
    #[serde(default)]
    pub meters: RevPos,
    #[serde(default)]
    pub mappings: RevPos,
    #[serde(default)]
    pub allocations: RevPos,
    #[serde(default)]
    pub launches: RevPos,
    #[serde(default)]
    pub plans: RevPos,
}

/// The exporting machine, as it describes itself.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MachineInfo {
    /// The name the machine records its usage under; the puller stores the
    /// batch under it too.
    pub name: String,
    pub hostname: String,
    pub os: String,
    /// `tracti` version on the machine.
    pub version: String,
}

/// A login seen on the exporting machine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SyncAccount {
    pub provider: Provider,
    pub account_id: String,
    /// Present when the login was detected from the tool's login state (not
    /// only seen in logs).
    pub detected: bool,
    pub plan: Option<String>,
    pub tier: Option<String>,
    pub source: Option<String>,
}

/// A change in a machine's own login metadata. Provider readings already
/// travel with their observation times in the meters stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PlanObservation {
    pub account: crate::DetectedAccount,
    pub observed_at: DateTime<Utc>,
}

/// How the exporting machine resolved one of its working directories.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DirMapping {
    pub cwd: String,
    pub project: Option<Project>,
    pub method: ResolveMethod,
}

/// What a puller asks `tracti sync export` for (one JSON line on its stdin).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ExportRequest {
    pub protocol: u32,
    /// Rows already received.
    #[serde(default)]
    pub cursor: SyncCursor,
    /// The exporter's database id the cursor belongs to. When the exporter
    /// has a different database now, it ignores the cursor and starts over.
    #[serde(default)]
    pub db_id: Option<String>,
    /// Rows per table per batch (default [`DEFAULT_PAGE`]).
    #[serde(default)]
    pub limit: Option<usize>,
    /// Only say who is answering: the exporter skips its scan and writes one
    /// batch with no rows (its machine, version and protocol). Exporters
    /// older than this field ignore it and export as usual; a prober reads
    /// the first batch and hangs up.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub probe: bool,
}

/// Default rows per table in one batch.
pub const DEFAULT_PAGE: usize = 5_000;

/// Strength of the evidence for an account. Values are persisted by the
/// store. Older senders did not distinguish a login guess from a log owner.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
#[repr(i64)]
pub enum AccountSource {
    #[default]
    Legacy = 0,
    Login = 1,
    Session = 2,
    Recorded = 3,
}

/// One page of a machine's own rows (`tracti sync export` writes one per line).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SyncBatch {
    pub protocol: u32,
    /// The exporting machine; every row in the batch is its own.
    pub machine: MachineInfo,
    /// Random id of the exporting database.
    pub db_id: String,
    /// The request's cursor was ignored (it belonged to another database):
    /// this export starts from the beginning.
    #[serde(default)]
    pub reset: bool,
    /// Every account on the machine (small; sent in full each time).
    #[serde(default)]
    pub accounts: Vec<SyncAccount>,
    #[serde(default)]
    pub mappings: Vec<DirMapping>,
    #[serde(default)]
    pub events: Vec<UsageEvent>,
    #[serde(default)]
    pub sessions: Vec<SessionObservation>,
    /// Evidence in the same order as `events` and `sessions`. Absent on
    /// older peers. A later recorded owner can correct earlier login guesses.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub event_sources: Vec<AccountSource>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub session_sources: Vec<AccountSource>,
    #[serde(default)]
    pub meters: Vec<MeterReading>,
    #[serde(default)]
    pub plans: Vec<PlanObservation>,
    /// Allocations this machine knows (its own edits and those it pulled:
    /// the latest edit wins wherever it arrives).
    #[serde(default)]
    pub allocations: Vec<AllocationRecord>,
    /// Session launches captured on the exporting machine (its own only).
    #[serde(default)]
    pub launches: Vec<SessionLaunch>,
    /// The exporting machine's resources as of this export (the first
    /// batch only). Optional both ways, so peers on older versions still
    /// sync: they neither send nor read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<SystemSample>,
    /// The cursor after this batch: the next request's cursor once stored.
    pub upto: SyncCursor,
    /// More rows are waiting after `upto` (another batch follows).
    #[serde(default)]
    pub more: bool,
}

impl SyncBatch {
    /// Rows carried (accounts excluded: they are re-sent every time).
    pub fn rows(&self) -> usize {
        self.mappings.len()
            + self.events.len()
            + self.sessions.len()
            + self.meters.len()
            + self.plans.len()
            + self.allocations.len()
            + self.launches.len()
    }
}

/// Data changed (`GET /v1/events` of `tracti serve`, and the TUI's live refresh).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UpdateEvent {
    pub kind: UpdateKind,
    /// The machine whose data changed.
    pub machine: String,
    /// Rows written.
    pub rows: usize,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UpdateKind {
    /// This machine's own logs were scanned.
    Scan,
    /// Data was pulled from a peer.
    Pull,
}
