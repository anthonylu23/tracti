//! The one API every interface uses.
//!
//! Two implementations: `Engine` (in `tracti-engine`, reads a store in-process)
//! and `HttpClient` (in `tracti-client`, talks to `tracti serve`). The TUI and CLI
//! (which agents use through the `tracti` skill) depend only on this trait. Each method maps 1:1 to an
//! HTTP endpoint ([`routes`]), except release checks and peer methods, which act on the
//! machine itself and are not served; see `docs/dev/architecture.md`.

use crate::alloc::{Allocation, AllocationInput, AllocationKey, CheckQuery, CheckResult};
use crate::efficiency::{EfficiencyQuery, EfficiencyTable};
use crate::entity::{
    Account, Machine, MeterWindow, ProjectSummary, Session, Status, UnresolvedDir,
};
use crate::meter::{
    ForecastQuery, MeterHistoryQuery, MeterSeries, Resets, ResetsQuery, WindowForecast,
};
use crate::misc::{MiscEstimate, MiscQuery};
use crate::peers::{DiscoverQuery, PeerCandidate, PeerInput, PeerKey, Probe};
use crate::query::{SessionQuery, UsageQuery, UsageTable};
use crate::system::{MachineSystem, SystemQuery};
use crate::tree::{TreeNode, TreeQuery};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ApiErrorKind {
    NotFound,
    InvalidArgument,
    /// The caller is not allowed (`tracti serve`: not an allowed tailnet login).
    Forbidden,
    Unavailable,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, thiserror::Error)]
#[error("{kind:?}: {message}")]
pub struct ApiError {
    pub kind: ApiErrorKind,
    pub message: String,
}

impl ApiError {
    pub fn invalid(m: impl Into<String>) -> Self {
        Self {
            kind: ApiErrorKind::InvalidArgument,
            message: m.into(),
        }
    }
    pub fn not_found(m: impl Into<String>) -> Self {
        Self {
            kind: ApiErrorKind::NotFound,
            message: m.into(),
        }
    }
    pub fn internal(m: impl std::fmt::Display) -> Self {
        Self {
            kind: ApiErrorKind::Internal,
            message: m.to_string(),
        }
    }
    pub fn forbidden(m: impl Into<String>) -> Self {
        Self {
            kind: ApiErrorKind::Forbidden,
            message: m.into(),
        }
    }
    pub fn unavailable(m: impl Into<String>) -> Self {
        Self {
            kind: ApiErrorKind::Unavailable,
            message: m.into(),
        }
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

/// `GET /v1/projects` parameters.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RangeQuery {
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
}

pub trait TractiApi {
    /// Release newer than the running client on the selected channel. Always checked on this
    /// machine, including when usage comes from a remote server.
    fn available_update(
        &self,
        current: &str,
        channel: crate::UpdateChannel,
    ) -> ApiResult<Option<crate::Release>>;
    /// `GET /v1/usage`: grouped, filtered, optionally bucketed usage.
    fn usage(&self, q: &UsageQuery) -> ApiResult<UsageTable>;
    /// `GET /v1/sessions`.
    fn sessions(&self, q: &SessionQuery) -> ApiResult<Vec<Session>>;
    /// `GET /v1/sessions/{provider}/{id}`.
    fn session(&self, provider: crate::Provider, session_id: &str) -> ApiResult<Session>;
    /// `GET /v1/tree`: usage rolled up account → project → session → children.
    fn tree(&self, q: &TreeQuery) -> ApiResult<TreeNode>;
    /// `GET /v1/accounts`.
    fn accounts(&self) -> ApiResult<Vec<Account>>;
    /// `GET /v1/machines`.
    fn machines(&self) -> ApiResult<Vec<Machine>>;
    /// `GET /v1/projects`.
    fn projects(&self, q: &RangeQuery) -> ApiResult<Vec<ProjectSummary>>;
    /// `GET /v1/projects/unresolved`: working directories outside any
    /// repository (each its own `dir:` project), and usage with none known.
    fn unresolved(&self, q: &RangeQuery) -> ApiResult<Vec<UnresolvedDir>>;
    /// `GET /v1/meters`: latest reading of every plan window.
    fn meters(&self) -> ApiResult<Vec<MeterWindow>>;
    /// `GET /v1/pricing`: effective local rates and catalog freshness.
    fn pricing(&self) -> ApiResult<Vec<crate::PricingTable>>;
    /// `GET /v1/status`: where answers come from and how fresh each machine is.
    fn status(&self) -> ApiResult<Status>;
    /// `GET /v1/meters/history`: readings of plan meters over time.
    fn meter_history(&self, q: &MeterHistoryQuery) -> ApiResult<Vec<MeterSeries>>;
    /// `GET /v1/forecast`: pace and projected run-out of current plan windows.
    fn forecast(&self, q: &ForecastQuery) -> ApiResult<Vec<WindowForecast>>;
    /// `GET /v1/resets`: the next reset of each plan window, and windows
    /// that reset before their scheduled time.
    fn resets(&self, q: &ResetsQuery) -> ApiResult<Resets>;
    /// `GET /v1/misc`: plan usage not explained by local logs, per account and window.
    fn misc(&self, q: &MiscQuery) -> ApiResult<Vec<MiscEstimate>>;
    /// `GET /v1/efficiency`: cache use, subagent share and model mix.
    fn efficiency(&self, q: &EfficiencyQuery) -> ApiResult<EfficiencyTable>;
    /// `GET /v1/allocations`: every allocation.
    fn allocations(&self) -> ApiResult<Vec<Allocation>>;
    /// `PUT /v1/allocations`: create or replace the allocation of (node, window).
    fn put_allocation(&self, a: &AllocationInput) -> ApiResult<Allocation>;
    /// `DELETE /v1/allocations`: remove an allocation (not found if absent).
    fn delete_allocation(&self, k: &AllocationKey) -> ApiResult<()>;
    /// `GET /v1/check`: a node and its ancestors against their allocations.
    fn check(&self, q: &CheckQuery) -> ApiResult<CheckResult>;
    /// `GET /v1/system`: each machine's latest resource sample (CPU, memory,
    /// GPUs, temperatures, disk), with history when asked.
    fn system(&self, q: &SystemQuery) -> ApiResult<Vec<MachineSystem>>;
    /// Machines this one could pull from: its `[[peers]]`, nodes on its
    /// tailnet and `~/.ssh/config` hosts, optionally checked over SSH.
    /// Local only (not served over HTTP).
    fn discover_peers(&self, q: &DiscoverQuery) -> ApiResult<Vec<PeerCandidate>>;
    /// Try one peer over SSH. Local only.
    fn probe_peer(&self, p: &PeerInput) -> ApiResult<Probe>;
    /// Add a `[[peers]]` entry to `config.toml` (keeping the rest of the
    /// file as written). Does not check the peer first. Local only.
    fn add_peer(&self, p: &PeerInput) -> ApiResult<PeerCandidate>;
    /// Remove a `[[peers]]` entry and its pull state; what was pulled from
    /// it stays. Not found if absent. Local only.
    fn remove_peer(&self, k: &PeerKey) -> ApiResult<()>;
}

impl<T: TractiApi + ?Sized> TractiApi for Box<T> {
    fn available_update(
        &self,
        current: &str,
        channel: crate::UpdateChannel,
    ) -> ApiResult<Option<crate::Release>> {
        (**self).available_update(current, channel)
    }
    fn usage(&self, q: &UsageQuery) -> ApiResult<UsageTable> {
        (**self).usage(q)
    }
    fn sessions(&self, q: &SessionQuery) -> ApiResult<Vec<Session>> {
        (**self).sessions(q)
    }
    fn session(&self, provider: crate::Provider, session_id: &str) -> ApiResult<Session> {
        (**self).session(provider, session_id)
    }
    fn tree(&self, q: &TreeQuery) -> ApiResult<TreeNode> {
        (**self).tree(q)
    }
    fn accounts(&self) -> ApiResult<Vec<Account>> {
        (**self).accounts()
    }
    fn machines(&self) -> ApiResult<Vec<Machine>> {
        (**self).machines()
    }
    fn projects(&self, q: &RangeQuery) -> ApiResult<Vec<ProjectSummary>> {
        (**self).projects(q)
    }
    fn unresolved(&self, q: &RangeQuery) -> ApiResult<Vec<UnresolvedDir>> {
        (**self).unresolved(q)
    }
    fn meters(&self) -> ApiResult<Vec<MeterWindow>> {
        (**self).meters()
    }
    fn pricing(&self) -> ApiResult<Vec<crate::PricingTable>> {
        (**self).pricing()
    }
    fn status(&self) -> ApiResult<Status> {
        (**self).status()
    }
    fn meter_history(&self, q: &MeterHistoryQuery) -> ApiResult<Vec<MeterSeries>> {
        (**self).meter_history(q)
    }
    fn forecast(&self, q: &ForecastQuery) -> ApiResult<Vec<WindowForecast>> {
        (**self).forecast(q)
    }
    fn resets(&self, q: &ResetsQuery) -> ApiResult<Resets> {
        (**self).resets(q)
    }
    fn misc(&self, q: &MiscQuery) -> ApiResult<Vec<MiscEstimate>> {
        (**self).misc(q)
    }
    fn efficiency(&self, q: &EfficiencyQuery) -> ApiResult<EfficiencyTable> {
        (**self).efficiency(q)
    }
    fn allocations(&self) -> ApiResult<Vec<Allocation>> {
        (**self).allocations()
    }
    fn put_allocation(&self, a: &AllocationInput) -> ApiResult<Allocation> {
        (**self).put_allocation(a)
    }
    fn delete_allocation(&self, k: &AllocationKey) -> ApiResult<()> {
        (**self).delete_allocation(k)
    }
    fn check(&self, q: &CheckQuery) -> ApiResult<CheckResult> {
        (**self).check(q)
    }
    fn system(&self, q: &SystemQuery) -> ApiResult<Vec<MachineSystem>> {
        (**self).system(q)
    }
    fn discover_peers(&self, q: &DiscoverQuery) -> ApiResult<Vec<PeerCandidate>> {
        (**self).discover_peers(q)
    }
    fn probe_peer(&self, p: &PeerInput) -> ApiResult<Probe> {
        (**self).probe_peer(p)
    }
    fn add_peer(&self, p: &PeerInput) -> ApiResult<PeerCandidate> {
        (**self).add_peer(p)
    }
    fn remove_peer(&self, k: &PeerKey) -> ApiResult<()> {
        (**self).remove_peer(k)
    }
}

/// Shared between a client's worker and its UI thread (the desktop app).
impl<T: TractiApi + ?Sized> TractiApi for std::sync::Arc<T> {
    fn available_update(
        &self,
        current: &str,
        channel: crate::UpdateChannel,
    ) -> ApiResult<Option<crate::Release>> {
        (**self).available_update(current, channel)
    }
    fn usage(&self, q: &UsageQuery) -> ApiResult<UsageTable> {
        (**self).usage(q)
    }
    fn sessions(&self, q: &SessionQuery) -> ApiResult<Vec<Session>> {
        (**self).sessions(q)
    }
    fn session(&self, provider: crate::Provider, session_id: &str) -> ApiResult<Session> {
        (**self).session(provider, session_id)
    }
    fn tree(&self, q: &TreeQuery) -> ApiResult<TreeNode> {
        (**self).tree(q)
    }
    fn accounts(&self) -> ApiResult<Vec<Account>> {
        (**self).accounts()
    }
    fn machines(&self) -> ApiResult<Vec<Machine>> {
        (**self).machines()
    }
    fn projects(&self, q: &RangeQuery) -> ApiResult<Vec<ProjectSummary>> {
        (**self).projects(q)
    }
    fn unresolved(&self, q: &RangeQuery) -> ApiResult<Vec<UnresolvedDir>> {
        (**self).unresolved(q)
    }
    fn meters(&self) -> ApiResult<Vec<MeterWindow>> {
        (**self).meters()
    }
    fn pricing(&self) -> ApiResult<Vec<crate::PricingTable>> {
        (**self).pricing()
    }
    fn status(&self) -> ApiResult<Status> {
        (**self).status()
    }
    fn meter_history(&self, q: &MeterHistoryQuery) -> ApiResult<Vec<MeterSeries>> {
        (**self).meter_history(q)
    }
    fn forecast(&self, q: &ForecastQuery) -> ApiResult<Vec<WindowForecast>> {
        (**self).forecast(q)
    }
    fn resets(&self, q: &ResetsQuery) -> ApiResult<Resets> {
        (**self).resets(q)
    }
    fn misc(&self, q: &MiscQuery) -> ApiResult<Vec<MiscEstimate>> {
        (**self).misc(q)
    }
    fn efficiency(&self, q: &EfficiencyQuery) -> ApiResult<EfficiencyTable> {
        (**self).efficiency(q)
    }
    fn allocations(&self) -> ApiResult<Vec<Allocation>> {
        (**self).allocations()
    }
    fn put_allocation(&self, a: &AllocationInput) -> ApiResult<Allocation> {
        (**self).put_allocation(a)
    }
    fn delete_allocation(&self, k: &AllocationKey) -> ApiResult<()> {
        (**self).delete_allocation(k)
    }
    fn check(&self, q: &CheckQuery) -> ApiResult<CheckResult> {
        (**self).check(q)
    }
    fn system(&self, q: &SystemQuery) -> ApiResult<Vec<MachineSystem>> {
        (**self).system(q)
    }
    fn discover_peers(&self, q: &DiscoverQuery) -> ApiResult<Vec<PeerCandidate>> {
        (**self).discover_peers(q)
    }
    fn probe_peer(&self, p: &PeerInput) -> ApiResult<Probe> {
        (**self).probe_peer(p)
    }
    fn add_peer(&self, p: &PeerInput) -> ApiResult<PeerCandidate> {
        (**self).add_peer(p)
    }
    fn remove_peer(&self, k: &PeerKey) -> ApiResult<()> {
        (**self).remove_peer(k)
    }
}

/// HTTP paths of the API served by `tracti serve`. The server and `tracti-client`
/// both use these.
///
/// `GET` and `DELETE` endpoints take their query type as a flat query string
/// (`application/x-www-form-urlencoded`, lists as repeated keys, e.g.
/// `group_by=project&group_by=model`). The only writes are allocations
/// (`PUT` with a JSON body, `DELETE`). Errors are an [`ApiError`] JSON
/// body with a matching status code (400, 403, 404, 503, 500).
pub mod routes {
    pub const USAGE: &str = "/v1/usage";
    pub const SESSIONS: &str = "/v1/sessions";
    /// `/v1/sessions/{provider}/{id}`.
    pub const SESSION: &str = "/v1/sessions/{provider}/{id}";
    pub const TREE: &str = "/v1/tree";
    pub const ACCOUNTS: &str = "/v1/accounts";
    pub const MACHINES: &str = "/v1/machines";
    pub const PROJECTS: &str = "/v1/projects";
    pub const UNRESOLVED: &str = "/v1/projects/unresolved";
    pub const METERS: &str = "/v1/meters";
    pub const PRICING: &str = "/v1/pricing";
    pub const STATUS: &str = "/v1/status";
    pub const METER_HISTORY: &str = "/v1/meters/history";
    pub const FORECAST: &str = "/v1/forecast";
    pub const RESETS: &str = "/v1/resets";
    pub const MISC: &str = "/v1/misc";
    pub const EFFICIENCY: &str = "/v1/efficiency";
    /// `GET` lists, `PUT` (JSON [`crate::AllocationInput`]) sets, `DELETE`
    /// (query [`crate::AllocationKey`]) removes.
    pub const ALLOCATIONS: &str = "/v1/allocations";
    pub const CHECK: &str = "/v1/check";
    pub const SYSTEM: &str = "/v1/system";
    /// Server-sent events; each `data:` line is a JSON `UpdateEvent`.
    pub const EVENTS: &str = "/v1/events";

    /// The default port of `tracti serve`.
    pub const DEFAULT_PORT: u16 = 7878;

    /// Path of one session.
    pub fn session(provider: crate::Provider, id: &str) -> String {
        format!("/v1/sessions/{provider}/{id}")
    }
}
