//! The API worker: a thread that owns the blocking [`TractiApi`] and serves
//! requests from the UI thread over channels, so the UI never blocks.
//!
//! Requests that queue up while the worker is busy are coalesced: only the
//! newest job per [`Slot`] runs, and the refresh hook runs at most once.
//! Background requests (preloading what other views show) run after every
//! foreground job, and a request that arrives while the worker is busy is
//! merged in between two jobs, so a click never waits behind a preload.
//!
//! Edits ([`Slot::Edit`]: allocations, adding and removing peers) are the
//! exception: they are never coalesced or dropped, and run before the reads
//! queued with them.
//!
//! Each slot fails on its own: an error in one panel's job never blanks
//! another. Phase-3 endpoints (forecast, misc, allocations) degrade
//! gracefully against an older `tracti serve` that lacks them: plan meters fall
//! back to `meters()` and allocation warnings are simply absent.

use crate::RefreshHook;
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, BTreeSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Receiver, Sender};
use tracti_model::api::RangeQuery;
use tracti_model::{
    Account, AllocState, AllocWindow, Allocation, AllocationInput, AllocationKey, AllocationStatus,
    CheckQuery, Dim, DiscoverQuery, EfficiencyQuery, EfficiencyTable, ForecastBasis, ForecastQuery,
    MachineSystem, MeterWindow, MiscEstimate, MiscQuery, NodeId, PeerCandidate, PeerInput, PeerKey,
    Probe, ProjectSummary, Provider, Resets, ResetsQuery, Session, SessionQuery, Status,
    SystemQuery, TractiApi, TreeNode, TreeNodeKind, TreeQuery, UnresolvedDir, UsageQuery, UsageRow,
    UsageTable, WindowForecast,
};

/// Name of the worker thread (the panic hook keeps the terminal intact
/// when a panic happens here; it is reported as an error instead).
pub const THREAD_NAME: &str = "tracti-api";

/// What a reply updates. One in-flight job per slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Slot {
    Header,
    Overview,
    /// Plan meters with pace forecasts and misc estimates (overview).
    Plan,
    /// Allocations evaluated against usage (header, overview, tree).
    Alerts,
    Tree,
    Sessions,
    SessionDetail,
    Projects,
    /// Usage per model, and per provider under each model.
    Models,
    Machines,
    /// Each machine's resources (Compute Usage), reloaded on a timer.
    Compute,
    Explore,
    /// The values Explore's filter picker lists.
    ExploreValues,
    Efficiency,
    /// Peer candidates (configured, on the tailnet, in `~/.ssh/config`).
    Peers,
    /// A check of one SSH destination typed in by hand.
    PeerProbe,
    /// An allocation put or delete, a peer added or removed. Every edit
    /// runs (none is superseded).
    Edit,
    /// The refresh hook (local rescan).
    Scan,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Job {
    Header {
        from: Option<DateTime<Utc>>,
    },
    Overview {
        from: Option<DateTime<Utc>>,
        tz_offset_secs: i32,
        /// Chart resolution (hours for a one-day range, else days).
        bucket: tracti_model::Bucket,
    },
    Tree {
        from: Option<DateTime<Utc>>,
    },
    Sessions {
        from: Option<DateTime<Utc>>,
        live: bool,
        /// Only sessions with usage under these nodes (e.g. a pane).
        filter: Vec<NodeId>,
    },
    SessionDetail {
        provider: Provider,
        id: String,
    },
    Projects {
        from: Option<DateTime<Utc>>,
    },
    Models {
        from: Option<DateTime<Utc>>,
    },
    Machines {
        from: Option<DateTime<Utc>>,
    },
    /// Latest samples, with history points over the last `history_secs`.
    Compute {
        history_secs: i64,
    },
    Explore {
        query: UsageQuery,
    },
    /// One dimension's values under Explore's filters, for its picker.
    ExploreValues {
        query: UsageQuery,
    },
    Plan {
        /// Start of the range searched for early (unscheduled) resets.
        from: Option<DateTime<Utc>>,
    },
    Alerts {
        /// Aligns `day` and `month` allocation windows to local time.
        tz_offset_secs: i32,
    },
    Efficiency {
        query: EfficiencyQuery,
    },
    PutAllocation(AllocationInput),
    DeleteAllocation(AllocationKey),
    DiscoverPeers(DiscoverQuery),
    ProbePeer(PeerInput),
    AddPeer(PeerInput),
    RemovePeer(PeerKey),
}

impl Job {
    pub fn slot(&self) -> Slot {
        match self {
            Job::Header { .. } => Slot::Header,
            Job::Overview { .. } => Slot::Overview,
            Job::Tree { .. } => Slot::Tree,
            Job::Sessions { .. } => Slot::Sessions,
            Job::SessionDetail { .. } => Slot::SessionDetail,
            Job::Projects { .. } => Slot::Projects,
            Job::Models { .. } => Slot::Models,
            Job::Machines { .. } => Slot::Machines,
            Job::Compute { .. } => Slot::Compute,
            Job::Explore { .. } => Slot::Explore,
            Job::ExploreValues { .. } => Slot::ExploreValues,
            Job::Plan { .. } => Slot::Plan,
            Job::Alerts { .. } => Slot::Alerts,
            Job::Efficiency { .. } => Slot::Efficiency,
            Job::DiscoverPeers(_) => Slot::Peers,
            Job::ProbePeer(_) => Slot::PeerProbe,
            Job::PutAllocation(_)
            | Job::DeleteAllocation(_)
            | Job::AddPeer(_)
            | Job::RemovePeer(_) => Slot::Edit,
        }
    }
}

/// One message to the worker: jobs plus whether to run the refresh hook first.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Request {
    pub rescan: bool,
    pub jobs: Vec<(u64, Job)>,
    /// Preloading: these jobs run after every foreground one.
    pub background: bool,
}

impl Request {
    /// Foreground jobs, without a rescan.
    pub fn jobs(jobs: Vec<(u64, Job)>) -> Request {
        Request {
            jobs,
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct HeaderData {
    pub status: Status,
    /// Totals over the selected range (`usage` with no grouping).
    pub total: UsageTable,
    pub accounts: Vec<Account>,
    /// Project id → name, all time.
    pub project_names: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OverviewData {
    /// Cost per provider and account, for the plan cards (`unknown`
    /// account: usage no account is known for, e.g. Antigravity).
    pub by_account: UsageTable,
    pub by_provider: UsageTable,
    /// Per bucket and provider, for the stacked chart.
    pub by_day: UsageTable,
    pub by_project: UsageTable,
    pub by_machine: UsageTable,
    pub by_model: UsageTable,
    /// Plan use outside local logs over the range, in API-equivalent USD:
    /// the sum of the tree's misc estimates (`None` when no account has
    /// one). Shown as its own share, never added to a total.
    pub misc_usd: Option<f64>,
    pub live_sessions: usize,
    /// Latest top-level sessions in range.
    pub recent: Vec<Session>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionDetail {
    pub session: Session,
    /// Descendants (subagents, continuations) with their own totals.
    pub children: Vec<Session>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectsData {
    pub projects: Vec<ProjectSummary>,
    pub unresolved: Vec<UnresolvedDir>,
}

/// One model's usage in range, and the providers (harnesses) it was used
/// through.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelUsage {
    pub model: String,
    /// Every provider's usage of the model summed. Sessions sum exactly:
    /// a session belongs to one provider.
    pub total: UsageRow,
    /// Per provider, most expensive first (at least one).
    pub via: Vec<(Provider, UsageRow)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelsData {
    /// Most expensive first.
    pub models: Vec<ModelUsage>,
    /// Every request in range once.
    pub total: UsageRow,
}

impl ModelsData {
    /// Group a usage table keyed by model and provider.
    pub fn from_table(t: UsageTable) -> ModelsData {
        let mut by_model: BTreeMap<String, ModelUsage> = BTreeMap::new();
        for r in t.rows {
            let model = r.key.get(&Dim::Model).cloned().unwrap_or_default();
            let Some(p) = r.key.get(&Dim::Provider).and_then(|p| p.parse().ok()) else {
                continue;
            };
            let m = by_model.entry(model.clone()).or_insert_with(|| ModelUsage {
                model,
                total: UsageRow {
                    key: BTreeMap::new(),
                    bucket_start: None,
                    tokens: Default::default(),
                    cost: Default::default(),
                    requests: 0,
                    unpriced_requests: 0,
                    estimated_requests: 0,
                    last_at: None,
                    sessions: 0,
                },
                via: Vec::new(),
            });
            add_row(&mut m.total, &r);
            m.via.push((p, r));
        }
        let by_cost = |a: &UsageRow, b: &UsageRow| b.cost.total().total_cmp(&a.cost.total());
        let mut models: Vec<ModelUsage> = by_model.into_values().collect();
        for m in &mut models {
            m.via.sort_by(|a, b| by_cost(&a.1, &b.1));
        }
        models.sort_by(|a, b| by_cost(&a.total, &b.total).then(a.model.cmp(&b.model)));
        ModelsData {
            models,
            total: t.total,
        }
    }
}

/// Add `r`'s usage into `into` (keys aside).
fn add_row(into: &mut UsageRow, r: &UsageRow) {
    into.tokens += r.tokens;
    into.cost += r.cost;
    into.requests += r.requests;
    into.unpriced_requests += r.unpriced_requests;
    into.estimated_requests += r.estimated_requests;
    into.sessions += r.sessions;
    into.last_at = into.last_at.max(r.last_at);
}

#[derive(Debug, Clone, PartialEq)]
pub struct MachinesData {
    pub status: Status,
    pub accounts: Vec<Account>,
    /// Providers with unattributed usage and the machines that recorded it.
    pub unaccounted: Vec<(Provider, Vec<String>)>,
    /// Usage in range per machine, and per provider and account
    /// (`unknown`: no account).
    pub by_machine: UsageTable,
    pub by_account: UsageTable,
}

/// Compute Usage includes every machine's latest resource sample.
#[derive(Debug, Clone, PartialEq)]
pub struct ComputeData {
    pub machines: Vec<MachineSystem>,
    /// When it was loaded (sparklines end here).
    pub at: DateTime<Utc>,
    /// The server predates resource samples (no `GET /v1/system`).
    pub unsupported: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExploreData {
    pub table: UsageTable,
    /// Session id → title, when grouping by session.
    pub session_titles: BTreeMap<String, String>,
}

/// Plan windows for the overview.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanData {
    /// Plan-wide and model-scoped windows, in API order. Surface scopes
    /// (shares of a window, not limits) are dropped.
    pub forecasts: Vec<WindowForecast>,
    /// The server has no forecast endpoint: `forecasts` were built from
    /// `meters()` and carry no pace or projection.
    pub legacy: bool,
    /// Misc estimates of the current windows (empty when unavailable).
    pub misc: Vec<MiscEstimate>,
    /// Next reset of each window, and the early resets in range (empty
    /// when the server has no resets endpoint).
    pub resets: Resets,
}

/// Allocations and their state (each node checked with `own_only`, as the
/// CLI's warnings do).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AlertsData {
    pub allocations: Vec<Allocation>,
    pub statuses: Vec<AllocationStatus>,
}

impl AlertsData {
    pub fn allocation(&self, id: &NodeId, window: AllocWindow) -> Option<&Allocation> {
        self.allocations
            .iter()
            .find(|a| &a.node == id && a.window == window)
    }

    /// Statuses close to or over their limit, worst first.
    pub fn warnings(&self) -> Vec<&AllocationStatus> {
        let mut v: Vec<&AllocationStatus> = self
            .statuses
            .iter()
            .filter(|s| matches!(s.state, AllocState::Warn | AllocState::Over))
            .collect();
        v.sort_by(|a, b| {
            (b.state == AllocState::Over)
                .cmp(&(a.state == AllocState::Over))
                .then(
                    b.fraction
                        .unwrap_or(0.0)
                        .total_cmp(&a.fraction.unwrap_or(0.0)),
                )
        });
        v
    }

    /// The statuses of one node's own allocations.
    pub fn for_node<'a>(&'a self, id: &'a NodeId) -> impl Iterator<Item = &'a AllocationStatus> {
        self.statuses
            .iter()
            .filter(move |s| s.allocation.node == *id)
    }

    /// The most urgent status and how many other limits this row has.
    /// A single limit can have multiple quota pool results.
    pub fn limit_summary<'a>(&'a self, id: &'a NodeId) -> Option<(&'a AllocationStatus, usize)> {
        let worst = self.for_node(id).max_by(|a, b| {
            a.state.severity().cmp(&b.state.severity()).then_with(|| {
                a.fraction
                    .unwrap_or_default()
                    .total_cmp(&b.fraction.unwrap_or_default())
            })
        })?;
        let others = self
            .allocations
            .iter()
            .filter(|a| a.node == *id && a.window != worst.allocation.window)
            .count();
        Some((worst, others))
    }
}

/// A tree refresh can change the selection or the saved value while a
/// draft or a deletion prompt is open. Both clients guard the same edit.
pub fn allocation_problem(
    selected: Option<&TreeNode>,
    alerts: Option<&AlertsData>,
    node: &NodeId,
    window: AllocWindow,
    original: Option<&Allocation>,
) -> Option<&'static str> {
    if selected.and_then(|n| n.id.as_ref()) != Some(node) {
        Some("The original target is no longer selected.")
    } else if alerts.and_then(|a| a.allocation(node, window)) != original {
        Some("This limit changed while you were editing it.")
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct EfficiencyData {
    pub table: EfficiencyTable,
    /// Session id → title, when grouping by session.
    pub session_titles: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Payload {
    Header(Box<HeaderData>),
    Overview(Box<OverviewData>),
    Tree(Box<TreeNode>),
    Sessions(Vec<Session>),
    SessionDetail(Box<SessionDetail>),
    Projects(Box<ProjectsData>),
    Models(Box<ModelsData>),
    Machines(Box<MachinesData>),
    Compute(Box<ComputeData>),
    Explore(Box<ExploreData>),
    ExploreValues(Box<ExploreData>),
    Plan(Box<PlanData>),
    Alerts(Box<AlertsData>),
    Efficiency(Box<EfficiencyData>),
    /// An allocation was stored (as the API returned it).
    AllocationSaved(Box<Allocation>),
    /// An allocation was removed.
    AllocationDeleted(AllocationKey),
    Peers(Vec<PeerCandidate>),
    /// The check of a destination typed in by hand.
    PeerProbe(Box<(PeerInput, Probe)>),
    /// A peer was added to the config.
    PeerAdded(Box<PeerCandidate>),
    /// A peer was removed from the config.
    PeerRemoved(PeerKey),
    /// The refresh hook ran and stored this many rows.
    Scanned(u64),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub slot: Slot,
    pub generation: u64,
    pub result: Result<Payload, String>,
}

fn msg(e: tracti_model::ApiError) -> String {
    e.message
}

/// Run one job against the API.
pub fn execute(api: &dyn TractiApi, job: &Job) -> Result<Payload, String> {
    match job {
        Job::Header { from } => {
            let status = api.status().map_err(msg)?;
            let total = api
                .usage(&UsageQuery {
                    from: *from,
                    ..Default::default()
                })
                .map_err(msg)?;
            let accounts = api.accounts().map_err(msg)?;
            let project_names = api
                .projects(&RangeQuery::default())
                .map_err(msg)?
                .into_iter()
                .map(|p| (p.project.id, p.project.name))
                .collect();
            Ok(Payload::Header(Box::new(HeaderData {
                status,
                total,
                accounts,
                project_names,
            })))
        }
        Job::Overview {
            from,
            tz_offset_secs,
            bucket,
        } => {
            let q = |group_by: Vec<Dim>, limit: Option<usize>| UsageQuery {
                from: *from,
                group_by,
                tz_offset_secs: *tz_offset_secs,
                limit,
                ..Default::default()
            };
            let by_account = api
                .usage(&q(vec![Dim::Provider, Dim::Account], None))
                .map_err(msg)?;
            let by_provider = api.usage(&q(vec![Dim::Provider], None)).map_err(msg)?;
            let by_day = api
                .usage(&UsageQuery {
                    bucket: Some(*bucket),
                    ..q(vec![Dim::Provider], None)
                })
                .map_err(msg)?;
            let by_project = api.usage(&q(vec![Dim::Project], Some(12))).map_err(msg)?;
            let by_machine = api.usage(&q(vec![Dim::Machine], None)).map_err(msg)?;
            let by_model = api.usage(&q(vec![Dim::Model], Some(12))).map_err(msg)?;
            let misc_usd = misc_usd(api, *from);
            let live_sessions = api
                .sessions(&SessionQuery {
                    // Live sessions were active in the last 10 minutes;
                    // a short window keeps this query cheap.
                    from: Some(Utc::now() - chrono::Duration::minutes(15)),
                    live: true,
                    ..Default::default()
                })
                .map_err(msg)?
                .len();
            let recent = api
                .sessions(&SessionQuery {
                    from: *from,
                    limit: Some(20),
                    ..Default::default()
                })
                .map_err(msg)?;
            Ok(Payload::Overview(Box::new(OverviewData {
                by_account,
                by_provider,
                by_day,
                by_project,
                by_machine,
                by_model,
                misc_usd,
                live_sessions,
                recent,
            })))
        }
        Job::Tree { from } => api
            .tree(&TreeQuery {
                from: *from,
                ..Default::default()
            })
            .map(|t| Payload::Tree(Box::new(t)))
            .map_err(msg),
        Job::Sessions { from, live, filter } => api
            .sessions(&SessionQuery {
                from: *from,
                live: *live,
                filter: filter.clone(),
                limit: Some(1000),
                ..Default::default()
            })
            .map(Payload::Sessions)
            .map_err(msg),
        Job::SessionDetail { provider, id } => {
            let session = api.session(*provider, id).map_err(msg)?;
            let mut children = api
                .sessions(&SessionQuery {
                    filter: vec![NodeId::Session {
                        provider: *provider,
                        session_id: id.clone(),
                    }],
                    include_children: true,
                    ..Default::default()
                })
                .map_err(msg)?;
            children.retain(|s| s.session_id != *id);
            children.sort_by(|a, b| b.cost.total().total_cmp(&a.cost.total()));
            Ok(Payload::SessionDetail(Box::new(SessionDetail {
                session,
                children,
            })))
        }
        Job::Projects { from } => {
            let r = RangeQuery {
                from: *from,
                to: None,
            };
            Ok(Payload::Projects(Box::new(ProjectsData {
                projects: api.projects(&r).map_err(msg)?,
                unresolved: api.unresolved(&r).map_err(msg)?,
            })))
        }
        Job::Models { from } => {
            let t = api
                .usage(&UsageQuery {
                    from: *from,
                    group_by: vec![Dim::Model, Dim::Provider],
                    ..Default::default()
                })
                .map_err(msg)?;
            Ok(Payload::Models(Box::new(ModelsData::from_table(t))))
        }
        Job::Machines { from } => {
            let q = |group_by| UsageQuery {
                from: *from,
                group_by,
                ..Default::default()
            };
            Ok(Payload::Machines(Box::new(MachinesData {
                status: api.status().map_err(msg)?,
                accounts: api.accounts().map_err(msg)?,
                unaccounted: unaccounted(api),
                by_machine: api.usage(&q(vec![Dim::Machine])).map_err(msg)?,
                by_account: api
                    .usage(&q(vec![Dim::Provider, Dim::Account]))
                    .map_err(msg)?,
            })))
        }
        Job::Compute { history_secs } => {
            let at = Utc::now();
            let q = SystemQuery {
                machine: None,
                history_from: Some(at - chrono::Duration::seconds(*history_secs)),
            };
            let (machines, unsupported) = match api.system(&q) {
                Ok(m) => (m, false),
                // An older `tracti serve`.
                Err(e) if e.kind == tracti_model::ApiErrorKind::NotFound => (Vec::new(), true),
                Err(e) => return Err(msg(e)),
            };
            Ok(Payload::Compute(Box::new(ComputeData {
                machines,
                at,
                unsupported,
            })))
        }
        Job::Explore { query } => Ok(Payload::Explore(Box::new(explore(api, query)?))),
        Job::ExploreValues { query } => Ok(Payload::ExploreValues(Box::new(explore(api, query)?))),
        Job::Plan { from } => Ok(Payload::Plan(Box::new(plan(api, *from)?))),
        Job::Alerts { tz_offset_secs } => {
            Ok(Payload::Alerts(Box::new(alerts(api, *tz_offset_secs))))
        }
        Job::Efficiency { query } => {
            let table = api.efficiency(query).map_err(msg)?;
            let session_titles = if query.group_by.contains(&Dim::Session) {
                session_titles(api, query.from, query.to, &query.filter)?
            } else {
                BTreeMap::new()
            };
            Ok(Payload::Efficiency(Box::new(EfficiencyData {
                table,
                session_titles,
            })))
        }
        Job::PutAllocation(a) => api
            .put_allocation(a)
            .map(|a| Payload::AllocationSaved(Box::new(a)))
            .map_err(msg),
        Job::DeleteAllocation(k) => api
            .delete_allocation(k)
            .map(|()| Payload::AllocationDeleted(k.clone()))
            .map_err(msg),
        Job::DiscoverPeers(q) => api.discover_peers(q).map(Payload::Peers).map_err(msg),
        Job::ProbePeer(p) => api
            .probe_peer(p)
            .map(|probe| Payload::PeerProbe(Box::new((p.clone(), probe))))
            .map_err(msg),
        Job::AddPeer(p) => api
            .add_peer(p)
            .map(|c| Payload::PeerAdded(Box::new(c)))
            .map_err(msg),
        Job::RemovePeer(k) => api
            .remove_peer(k)
            .map(|()| Payload::PeerRemoved(k.clone()))
            .map_err(msg),
    }
}

/// Usage for Explore, with session titles when grouped by session.
fn explore(api: &dyn TractiApi, query: &UsageQuery) -> Result<ExploreData, String> {
    let table = api.usage(query).map_err(msg)?;
    let session_titles = if query.group_by.contains(&Dim::Session) {
        session_titles(api, query.from, query.to, &query.filter)?
    } else {
        BTreeMap::new()
    };
    Ok(ExploreData {
        table,
        session_titles,
    })
}

/// The tree's misc estimates over the range, summed (an extra: `None` on
/// error or when no account has an estimate).
fn misc_usd(api: &dyn TractiApi, from: Option<DateTime<Utc>>) -> Option<f64> {
    let root = api
        .tree(&TreeQuery {
            from,
            depth: Some(2),
            ..Default::default()
        })
        .ok()?;
    let est: Vec<f64> = root
        .children
        .iter()
        .flat_map(|a| &a.children)
        .filter(|n| n.kind == TreeNodeKind::Misc)
        .filter_map(|n| n.plan.as_ref()?.est_cost_usd)
        .collect();
    (!est.is_empty()).then(|| est.iter().sum())
}

/// Providers whose usage (all time) has no account, with the machines it
/// came from. An extra: empty on error.
fn unaccounted(api: &dyn TractiApi) -> Vec<(Provider, Vec<String>)> {
    let Ok(t) = api.usage(&UsageQuery {
        group_by: vec![Dim::Provider, Dim::Account, Dim::Machine],
        ..Default::default()
    }) else {
        return Vec::new();
    };
    let mut out: BTreeMap<Provider, BTreeSet<String>> = BTreeMap::new();
    for r in &t.rows {
        let account = r.key.get(&Dim::Account).map_or("", String::as_str);
        if !(account.is_empty() || account == "unknown") {
            continue;
        }
        if let Some(p) = r.key.get(&Dim::Provider).and_then(|p| p.parse().ok()) {
            out.entry(p)
                .or_default()
                .extend(r.key.get(&Dim::Machine).cloned());
        }
    }
    out.into_iter()
        .map(|(p, m)| (p, m.into_iter().collect()))
        .collect()
}

/// Titles (or agent names) of sessions in range, for session rows.
fn session_titles(
    api: &dyn TractiApi,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
    filter: &[NodeId],
) -> Result<BTreeMap<String, String>, String> {
    let sessions = api
        .sessions(&SessionQuery {
            from,
            to,
            filter: filter.to_vec(),
            include_children: true,
            ..Default::default()
        })
        .map_err(msg)?;
    Ok(sessions
        .into_iter()
        .filter_map(|s| s.title.or(s.agent_name).map(|t| (s.session_id, t)))
        .collect())
}

/// A forecast-shaped view of a bare meter reading (servers without
/// `/v1/forecast`): no pace or projection, stale once its window reset.
fn legacy_forecast(m: MeterWindow, now: DateTime<Utc>) -> WindowForecast {
    WindowForecast {
        provider: m.provider,
        account_id: m.account_id,
        window: m.window,
        window_minutes: m.window_minutes,
        scope: m.scope,
        plan: m.plan,
        used_percent: m.used_percent,
        observed_at: m.observed_at,
        resets_at: m.resets_at,
        window_start: None,
        elapsed_fraction: None,
        pace: None,
        rate_percent_per_hour: None,
        projected_at_reset: None,
        runs_out_at: None,
        basis: ForecastBasis::Insufficient,
        stale: m.resets_at.is_some_and(|r| r <= now),
        readings: 1,
    }
}

/// Whether a meter scope is a limit of its own (plan-wide or model-scoped),
/// as opposed to a surface's share of a window.
pub fn is_limit_scope(scope: &str) -> bool {
    !scope.starts_with("surface:")
}

fn plan(api: &dyn TractiApi, from: Option<DateTime<Utc>>) -> Result<PlanData, String> {
    let (mut forecasts, legacy) = match api.forecast(&ForecastQuery::default()) {
        Ok(f) => (f, false),
        // An older server: plain readings, without pace.
        Err(_) => {
            let now = Utc::now();
            let meters = api.meters().map_err(msg)?;
            let f = meters
                .into_iter()
                .map(|m| legacy_forecast(m, now))
                .collect();
            (f, true)
        }
    };
    forecasts.retain(|f| is_limit_scope(&f.scope));
    // Misc is an extra: without it the meters still show.
    let misc = api.misc(&MiscQuery::default()).unwrap_or_default();
    // So are resets.
    let resets = api
        .resets(&ResetsQuery {
            from,
            ..Default::default()
        })
        .unwrap_or_default();
    Ok(PlanData {
        forecasts,
        legacy,
        misc,
        resets,
    })
}

/// Allocations checked one node at a time with `own_only` (as the CLI's
/// warnings do). Failures (e.g. an older server) leave it empty: warnings
/// are an extra and never an error.
fn alerts(api: &dyn TractiApi, tz_offset_secs: i32) -> AlertsData {
    let Ok(allocations) = api.allocations() else {
        return AlertsData::default();
    };
    let nodes: BTreeSet<NodeId> = allocations.iter().map(|a| a.node.clone()).collect();
    let mut statuses = Vec::new();
    for node in nodes {
        let q = CheckQuery {
            tz_offset_secs,
            own_only: true,
            ..CheckQuery::new(node)
        };
        if let Ok(r) = api.check(&q) {
            statuses.extend(r.statuses);
        }
    }
    AlertsData {
        allocations,
        statuses,
    }
}

fn panic_text(p: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        s.to_string()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".into()
    }
}

/// Jobs waiting for the worker: every edit in order, then the newest job
/// per slot, foreground before background (each in slot order).
#[derive(Debug, Default)]
pub struct Queue {
    pub rescan: bool,
    edits: Vec<(u64, Job)>,
    /// slot → (generation, job, background)
    jobs: BTreeMap<Slot, (u64, Job, bool)>,
}

impl Queue {
    pub fn push(&mut self, r: Request) {
        self.rescan |= r.rescan;
        for (generation, job) in r.jobs {
            match job.slot() {
                Slot::Edit => self.edits.push((generation, job)),
                slot => {
                    self.jobs.insert(slot, (generation, job, r.background));
                }
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.rescan && self.edits.is_empty() && self.jobs.is_empty()
    }

    /// The next job to run.
    pub fn pop(&mut self) -> Option<(Slot, u64, Job)> {
        if !self.edits.is_empty() {
            let (g, j) = self.edits.remove(0);
            return Some((Slot::Edit, g, j));
        }
        let slot = self
            .jobs
            .iter()
            .find(|(_, (_, _, bg))| !bg)
            .or_else(|| self.jobs.iter().next())
            .map(|(s, _)| *s)?;
        let (g, j, _) = self.jobs.remove(&slot)?;
        Some((slot, g, j))
    }
}

/// Merge queued requests: newest job per slot, rescan if any asked for it.
/// Edits are kept, all of them in order, and come first so the reads
/// queued with them see their effect; background jobs come last.
pub fn coalesce(reqs: impl IntoIterator<Item = Request>) -> (bool, Vec<(Slot, u64, Job)>) {
    let mut q = Queue::default();
    for r in reqs {
        q.push(r);
    }
    let rescan = q.rescan;
    let mut out = Vec::new();
    while let Some(j) = q.pop() {
        out.push(j);
    }
    (rescan, out)
}

/// The worker loop. Exits when the UI drops its request sender or reply receiver.
pub fn serve(
    api: Box<dyn TractiApi + Send>,
    mut hook: Option<RefreshHook>,
    requests: Receiver<Request>,
    replies: Sender<Reply>,
) {
    let mut queue = Queue::default();
    loop {
        if queue.is_empty() {
            match requests.recv() {
                Ok(r) => queue.push(r),
                Err(_) => return,
            }
        }
        // Whatever arrived meanwhile joins the queue before the next job.
        for r in requests.try_iter() {
            queue.push(r);
        }
        if std::mem::take(&mut queue.rescan)
            && let Some(h) = hook.as_mut()
        {
            let result = match catch_unwind(AssertUnwindSafe(&mut *h)) {
                Ok(Ok(rows)) => Ok(Payload::Scanned(rows)),
                Ok(Err(e)) => Err(format!("scan failed: {e:#}")),
                Err(p) => Err(format!("scan panicked: {}", panic_text(p))),
            };
            let reply = Reply {
                slot: Slot::Scan,
                generation: 0,
                result,
            };
            if replies.send(reply).is_err() {
                return;
            }
            continue;
        }
        let Some((slot, generation, job)) = queue.pop() else {
            continue;
        };
        let result = match catch_unwind(AssertUnwindSafe(|| execute(api.as_ref(), &job))) {
            Ok(r) => r,
            Err(p) => Err(format!("internal error: {}", panic_text(p))),
        };
        if replies
            .send(Reply {
                slot,
                generation,
                result,
            })
            .is_err()
        {
            return;
        }
    }
}
