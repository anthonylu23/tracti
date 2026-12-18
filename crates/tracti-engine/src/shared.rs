//! An [`Engine`] shared between threads (`tracti serve`'s request handlers,
//! the TUI's worker and its local rescans).

use crate::Engine;
use std::sync::{Arc, Mutex, MutexGuard};
use tracti_model::api::{ApiResult, RangeQuery};
use tracti_model::{
    Account, Allocation, AllocationInput, AllocationKey, CheckQuery, CheckResult, EfficiencyQuery,
    EfficiencyTable, ForecastQuery, Machine, MeterHistoryQuery, MeterSeries, MeterWindow,
    MiscEstimate, MiscQuery, ProjectSummary, Provider, Session, SessionQuery, Status, TractiApi,
    TreeNode, TreeQuery, UnresolvedDir, UsageQuery, UsageTable, WindowForecast,
};

/// A cloneable handle to one engine; release checks need no engine lock.
#[derive(Clone)]
pub struct SharedEngine(Arc<Mutex<Engine>>);

impl SharedEngine {
    pub fn new(engine: Engine) -> Self {
        SharedEngine(Arc::new(Mutex::new(engine)))
    }

    /// Lock the engine (a panic in another holder does not poison it for good).
    pub fn lock(&self) -> MutexGuard<'_, Engine> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl TractiApi for SharedEngine {
    fn available_update(
        &self,
        current: &str,
        channel: tracti_model::UpdateChannel,
    ) -> ApiResult<Option<tracti_model::Release>> {
        tracti_release::available_update(current, channel)
    }

    fn usage(&self, q: &UsageQuery) -> ApiResult<UsageTable> {
        self.lock().usage(q)
    }
    fn sessions(&self, q: &SessionQuery) -> ApiResult<Vec<Session>> {
        self.lock().sessions(q)
    }
    fn session(&self, provider: Provider, session_id: &str) -> ApiResult<Session> {
        self.lock().session(provider, session_id)
    }
    fn tree(&self, q: &TreeQuery) -> ApiResult<TreeNode> {
        self.lock().tree(q)
    }
    fn accounts(&self) -> ApiResult<Vec<Account>> {
        self.lock().accounts()
    }
    fn machines(&self) -> ApiResult<Vec<Machine>> {
        self.lock().machines()
    }
    fn projects(&self, q: &RangeQuery) -> ApiResult<Vec<ProjectSummary>> {
        self.lock().projects(q)
    }
    fn unresolved(&self, q: &RangeQuery) -> ApiResult<Vec<UnresolvedDir>> {
        self.lock().unresolved(q)
    }
    fn meters(&self) -> ApiResult<Vec<MeterWindow>> {
        self.lock().meters()
    }
    fn pricing(&self) -> ApiResult<Vec<tracti_model::PricingTable>> {
        self.lock().pricing()
    }
    fn status(&self) -> ApiResult<Status> {
        self.lock().status()
    }
    fn meter_history(&self, q: &MeterHistoryQuery) -> ApiResult<Vec<MeterSeries>> {
        self.lock().meter_history(q)
    }
    fn forecast(&self, q: &ForecastQuery) -> ApiResult<Vec<WindowForecast>> {
        self.lock().forecast(q)
    }
    fn resets(&self, q: &tracti_model::ResetsQuery) -> ApiResult<tracti_model::Resets> {
        self.lock().resets(q)
    }
    fn misc(&self, q: &MiscQuery) -> ApiResult<Vec<MiscEstimate>> {
        self.lock().misc(q)
    }
    fn efficiency(&self, q: &EfficiencyQuery) -> ApiResult<EfficiencyTable> {
        self.lock().efficiency(q)
    }
    fn allocations(&self) -> ApiResult<Vec<Allocation>> {
        self.lock().allocations()
    }
    fn put_allocation(&self, a: &AllocationInput) -> ApiResult<Allocation> {
        self.lock().put_allocation(a)
    }
    fn delete_allocation(&self, k: &AllocationKey) -> ApiResult<()> {
        self.lock().delete_allocation(k)
    }
    fn check(&self, q: &CheckQuery) -> ApiResult<CheckResult> {
        self.lock().check(q)
    }
    fn system(&self, q: &tracti_model::SystemQuery) -> ApiResult<Vec<tracti_model::MachineSystem>> {
        self.lock().system(q)
    }
    fn discover_peers(
        &self,
        q: &tracti_model::DiscoverQuery,
    ) -> ApiResult<Vec<tracti_model::PeerCandidate>> {
        self.lock().discover_peers(q)
    }
    fn probe_peer(&self, p: &tracti_model::PeerInput) -> ApiResult<tracti_model::Probe> {
        self.lock().probe_peer(p)
    }
    fn add_peer(&self, p: &tracti_model::PeerInput) -> ApiResult<tracti_model::PeerCandidate> {
        self.lock().add_peer(p)
    }
    fn remove_peer(&self, k: &tracti_model::PeerKey) -> ApiResult<()> {
        self.lock().remove_peer(k)
    }
}
