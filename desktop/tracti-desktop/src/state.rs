//! The app's state: what is shown, what was loaded, and the requests in
//! flight. Rendering lives in `ui`; data comes from the shared worker
//! (`tracti_view::worker`) through [`State::apply`].

use crate::backend::Backend;
use crate::settings::{Appearance, Settings};
use chrono::{DateTime, Utc};
use rune::TextEdit;
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender};
use std::time::Instant;
use tracti_model::{
    AllocWindow, Allocation, AllocationInput, AllocationKey, Bucket, Dim, DiscoverQuery,
    EfficiencyQuery, Limit, NodeId, PeerCandidate, PeerInput, PeerKey, Probe, Provider, TractiApi,
    TreeNode, TreeNodeKind, UpdateEvent, UsageQuery, UsageRow,
};
use tracti_sync::background::SyncNow;
use tracti_view::cache::Freshness;
use tracti_view::nav::{Range, explore_group_for, next_dim, node_for};
use tracti_view::worker::{
    self, AlertsData, ComputeData, EfficiencyData, ExploreData, HeaderData, Job, MachinesData,
    ModelsData, OverviewData, Payload, PlanData, ProjectsData, Reply, Request, SessionDetail, Slot,
};

/// The views, in sidebar order (⌘1–⌘9), and Settings (⌘,).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Overview,
    Sessions,
    Projects,
    Models,
    Machines,
    Explore,
    Efficiency,
    Compute,
    Jobs,
    Settings,
}

impl View {
    pub const ALL: [View; 9] = [
        View::Overview,
        View::Sessions,
        View::Projects,
        View::Models,
        View::Machines,
        View::Explore,
        View::Efficiency,
        View::Compute,
        View::Jobs,
    ];

    pub fn title(self) -> &'static str {
        match self {
            View::Overview => "Overview",
            View::Sessions => "Sessions",
            View::Projects => "Projects",
            View::Models => "Models",
            View::Machines => "Machines",
            View::Compute => "Compute Usage",
            View::Jobs => "Jobs",
            View::Explore => "Explore",
            View::Efficiency => "Efficiency",
            View::Settings => "Settings",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            View::Overview => "overview",
            View::Sessions => "sessions",
            View::Projects => "projects",
            View::Models => "models",
            View::Machines => "machines",
            View::Compute => "compute",
            View::Jobs => "jobs",
            View::Explore => "explore",
            View::Efficiency => "efficiency",
            View::Settings => "settings",
        }
    }
}

/// A transient line at the bottom of the window.
#[derive(Debug, Clone)]
pub struct Message {
    pub text: String,
    pub error: bool,
    pub at: Instant,
}

/// One visible row of the usage tree.
#[derive(Debug, Clone, PartialEq)]
pub struct TreeRow {
    /// Child indexes from the root.
    pub path: Vec<usize>,
    /// Stable across reloads (ids joined from the root).
    pub key: String,
    pub depth: usize,
    pub has_children: bool,
    pub expanded: bool,
}

#[derive(Debug, Default)]
pub struct TreeState {
    pub root: Option<TreeNode>,
    pub expanded: HashSet<String>,
    pub rows: Vec<TreeRow>,
    pub selected: Option<usize>,
    seeded: bool,
}

fn node_key(parent: &str, n: &TreeNode) -> String {
    let own =
        n.id.as_ref()
            .map_or_else(|| n.label.clone(), |id| id.to_string());
    if parent.is_empty() {
        own
    } else {
        format!("{parent}\u{1f}{own}")
    }
}

impl TreeState {
    pub fn node(&self, path: &[usize]) -> Option<&TreeNode> {
        let mut n = self.root.as_ref()?;
        for &i in path {
            n = n.children.get(i)?;
        }
        Some(n)
    }

    pub fn selected_row(&self) -> Option<&TreeRow> {
        self.rows.get(self.selected?)
    }

    pub fn selected_node(&self) -> Option<&TreeNode> {
        self.node(&self.selected_row()?.path)
    }

    pub fn set_root(&mut self, root: TreeNode) {
        if !self.seeded {
            // Accounts start open so projects are visible at a glance.
            for c in &root.children {
                self.expanded.insert(node_key("", c));
            }
            self.seeded = true;
        }
        self.root = Some(root);
        self.rebuild();
    }

    /// Recompute visible rows, keeping the selection on the same node.
    pub fn rebuild(&mut self) {
        let keep = self.selected_row().map(|r| r.key.clone());
        fn walk(
            n: &TreeNode,
            parent: &str,
            path: &mut Vec<usize>,
            expanded: &HashSet<String>,
            rows: &mut Vec<TreeRow>,
        ) {
            for (i, c) in n.children.iter().enumerate() {
                path.push(i);
                let key = node_key(parent, c);
                let open = expanded.contains(&key);
                rows.push(TreeRow {
                    path: path.clone(),
                    key: key.clone(),
                    depth: path.len() - 1,
                    has_children: !c.children.is_empty(),
                    expanded: open && !c.children.is_empty(),
                });
                if open {
                    walk(c, &key, path, expanded, rows);
                }
                path.pop();
            }
        }
        let mut rows = Vec::new();
        if let Some(root) = &self.root {
            walk(root, "", &mut Vec::new(), &self.expanded, &mut rows);
        }
        self.rows = rows;
        self.selected = keep
            .and_then(|k| self.rows.iter().position(|r| r.key == k))
            .or(self.selected)
            .map(|i| i.min(self.rows.len().saturating_sub(1)))
            .filter(|_| !self.rows.is_empty());
    }

    pub fn toggle(&mut self, i: usize) {
        let Some(row) = self.rows.get(i).cloned() else {
            return;
        };
        if !row.has_children {
            return;
        }
        if !self.expanded.remove(&row.key) {
            self.expanded.insert(row.key);
        }
        self.rebuild();
    }

    pub fn expand(&mut self) {
        let Some(i) = self.selected else { return };
        let Some(row) = self.rows.get(i).cloned() else {
            return;
        };
        if row.expanded {
            self.selected = Some((i + 1).min(self.rows.len() - 1));
        } else if row.has_children {
            self.toggle(i);
        }
    }

    pub fn collapse(&mut self) {
        let Some(i) = self.selected else { return };
        let Some(row) = self.rows.get(i).cloned() else {
            return;
        };
        if row.expanded {
            self.toggle(i);
        } else if row.path.len() > 1 {
            let parent = &row.path[..row.path.len() - 1];
            self.selected = self.rows.iter().position(|r| r.path == parent);
        }
    }

    /// Filters that select the highlighted row.
    pub fn filters_for(&self, i: usize) -> Result<(Vec<NodeId>, TreeNodeKind), String> {
        let row = self.rows.get(i).ok_or("nothing selected")?;
        let node = self.node(&row.path).ok_or("nothing selected")?;
        tracti_view::nav::tree_filters(node, self.node(&row.path[..1]))
    }
}

/// The allocation editor under the tree.
#[derive(Debug, Clone)]
pub struct AllocForm {
    /// The value the user saw before editing, also used for confirmation.
    original: Option<Allocation>,
    pub removing: bool,
    pub node: NodeId,
    pub window: AllocWindow,
    /// `$50` or `20%`.
    pub limit: TextEdit,
    pub error: Option<String>,
    /// Generation of the save in flight.
    pub saving: Option<u64>,
}

/// Settings › Machines: machines to pull from, found and checked when asked.
#[derive(Clone, Default)]
pub struct PeersForm {
    /// What the last search found (`None`: not searched yet).
    pub candidates: Option<Vec<PeerCandidate>>,
    pub searching: bool,
    /// Also tailnet nodes that are shared, tagged or offline.
    pub all: bool,
    /// A destination typed in by hand.
    pub address: TextEdit,
    pub checking: bool,
    /// The last check of a typed destination.
    pub checked: Option<(PeerInput, Probe)>,
    pub error: Option<String>,
    /// Adds and removes in flight: generation → destination.
    pub edits: BTreeMap<u64, String>,
}

impl PeersForm {
    /// An add or remove of `target` is in flight.
    pub fn busy(&self, target: &str) -> bool {
        self.edits.values().any(|t| t == target)
    }
}

/// Explore: a filter path, grouped dimensions and an optional time bucket.
#[derive(Debug)]
pub struct Explore {
    pub group_by: Vec<Dim>,
    pub bucket: Option<Bucket>,
    pub filters: Vec<NodeId>,
    pub data: Option<ExploreData>,
    /// The Filter button's list of dimensions is open.
    pub filter_menu: bool,
    /// The values picker: a dimension and the text narrowing it.
    pub picker: Option<(Dim, TextEdit)>,
    pub picker_data: Option<ExploreData>,
}

impl Default for Explore {
    fn default() -> Self {
        Explore {
            group_by: vec![Dim::Provider, Dim::Model],
            bucket: None,
            filters: Vec::new(),
            data: None,
            filter_menu: false,
            picker: None,
            picker_data: None,
        }
    }
}

impl Explore {
    /// Session and account values are only unique per provider, so
    /// provider is grouped too (hidden unless chosen) so every row drills.
    pub fn query(&self, from: Option<DateTime<Utc>>, tz_offset_secs: i32) -> UsageQuery {
        let mut group_by = self.group_by.clone();
        if (group_by.contains(&Dim::Session) || group_by.contains(&Dim::Account))
            && !group_by.contains(&Dim::Provider)
        {
            group_by.push(Dim::Provider);
        }
        UsageQuery {
            from,
            to: None,
            group_by,
            filter: self.filters.clone(),
            bucket: self.bucket,
            tz_offset_secs,
            limit: Some(500),
        }
    }

    fn values_query(&self, d: Dim, from: Option<DateTime<Utc>>) -> UsageQuery {
        let mut group_by = vec![d];
        if matches!(d, Dim::Session | Dim::Account) {
            group_by.push(Dim::Provider);
        }
        UsageQuery {
            from,
            group_by,
            filter: self.filters.clone(),
            limit: Some(500),
            ..Default::default()
        }
    }

    pub fn toggle(&mut self, d: Dim) {
        if let Some(i) = self.group_by.iter().position(|x| *x == d) {
            self.group_by.remove(i);
        } else {
            self.group_by.push(d);
        }
    }

    pub fn cycle_bucket(&mut self) {
        self.bucket = match self.bucket {
            None => Some(Bucket::Hour),
            Some(Bucket::Hour) => Some(Bucket::Day),
            Some(Bucket::Day) => Some(Bucket::Week),
            Some(Bucket::Week) => None,
        };
    }

    fn add_filter(&mut self, id: NodeId) {
        if !self.filters.contains(&id) {
            self.filters.push(id);
        }
    }

    /// Filter by one value of `d`; grouping by `d` then says nothing, so
    /// group one level down instead.
    pub fn filter_by(&mut self, d: Dim, id: NodeId) {
        self.add_filter(id);
        self.group_by.retain(|x| *x != d);
        if self.group_by.is_empty() {
            self.group_by.push(next_dim(d));
        }
    }

    /// Turn a row's key into filters and group by the next level.
    pub fn drill(&mut self, row: &UsageRow) -> Result<(), String> {
        if self.group_by.is_empty() {
            return Err("group by something first".into());
        }
        let mut drilled = Vec::new();
        for d in self.group_by.clone() {
            if let Some(id) = node_for(&row.key, d) {
                self.add_filter(id);
                drilled.push(d);
            }
        }
        if drilled.is_empty() {
            return Err("this row can't be used as a filter".into());
        }
        self.group_by.retain(|d| !drilled.contains(d));
        if self.group_by.is_empty() {
            let last = *drilled.last().unwrap_or(&Dim::Provider);
            self.group_by.push(next_dim(last));
        }
        Ok(())
    }
}

/// One turn of the Refresh icon, in seconds; also the least it turns.
pub const SPIN_SECS: f64 = 0.9;
const MIN_SPIN: std::time::Duration = std::time::Duration::from_millis(900);

pub struct State {
    pub view: View,
    pub placement: Option<rune::WindowPlacement>,
    pub range: Range,
    /// Synchronous answers for headless scenes and tests.
    pub api: Option<Arc<dyn TractiApi + Send + Sync>>,
    /// Requests to the worker (absent headless: scenes load synchronously).
    pub tx: Option<Sender<Request>>,
    pub replies: Option<Receiver<Reply>>,
    pub events: Option<Receiver<UpdateEvent>>,
    pub events_live: bool,
    pub updates: crate::updates::Updates,
    pub can_rescan: bool,
    /// A headless run: no worker; requests are answered synchronously.
    pub headless: bool,

    generation: u64,
    pending: BTreeMap<Slot, u64>,
    /// What each panel was loaded for: views with fresh data load nothing.
    fresh: Freshness,
    pub scanning: bool,
    /// When the Refresh icon started turning: it turns at least one full
    /// turn (`MIN_SPIN`), even when the sync is quicker.
    spin_from: Option<Instant>,
    initial_scan_sent: bool,
    /// Runs the background peer pull and meter poll now (local mode).
    pub sync: Option<SyncNow>,
    /// The pass a Refresh asked for, until it finishes.
    pub sync_ticket: Option<u64>,
    /// When the last sync (scan, or pull and poll) finished.
    pub last_sync: Option<Instant>,
    /// Seconds (frame clock) of the last timed refresh.
    pub last_poll: f64,
    pub event_dirty: bool,
    pub message: Option<Message>,
    pub tz_offset_secs: i32,

    pub header: Option<HeaderData>,
    pub overview: Option<OverviewData>,
    pub plan: Option<PlanData>,
    pub alerts: Option<AlertsData>,
    /// The overview chart's bucket under the pointer.
    pub chart_hover: Option<usize>,

    pub tree: TreeState,
    pub alloc: Option<AllocForm>,
    pub peers: PeersForm,
    /// Sessions as a flat list instead of the tree.
    pub flat: bool,
    pub sessions: Option<Vec<tracti_model::Session>>,
    pub session_sel: Option<(Provider, String)>,
    pub detail: Option<SessionDetail>,
    pub projects: Option<ProjectsData>,
    pub models: Option<ModelsData>,
    pub machines: Option<MachinesData>,
    /// Each machine's resources, reloaded every few seconds while shown.
    pub compute: Option<ComputeData>,
    /// Frame time of the last compute request.
    compute_at: f64,
    pub explore: Explore,
    pub efficiency_group: Dim,
    pub efficiency: Option<EfficiencyData>,
    pub efficiency_error: Option<String>,
    pub efficiency_sel: Option<usize>,
    /// Force an appearance (Settings, headless scenes); `None` follows
    /// the system.
    pub dark: Option<bool>,
    pub settings: Settings,
    /// Where settings are saved (`None`: never, as in tests).
    pub settings_path: Option<PathBuf>,
    /// Where the data comes from: a database path or a server.
    pub source: String,
    /// Launch at login, as the OS reports it (`None` until asked).
    pub login_item: Option<rune::LoginItemStatus>,
    /// The Jobs view: its own client and worker.
    pub jobs: crate::jobs::Jobs,
}

impl State {
    pub fn new(backend: Option<Backend>) -> State {
        let (api, can_rescan, sync, source) = match &backend {
            Some(b) => (
                Some(b.api.clone()),
                b.hook.is_some(),
                b.sync.clone(),
                b.source.clone(),
            ),
            None => (None, false, None, String::new()),
        };
        State {
            view: View::Overview,
            placement: None,
            range: Range::Week,
            api,
            tx: None,
            replies: None,
            events: None,
            events_live: false,
            updates: crate::updates::Updates::default(),
            can_rescan,
            headless: false,
            generation: 0,
            pending: BTreeMap::new(),
            fresh: Freshness::default(),
            scanning: false,
            spin_from: None,
            initial_scan_sent: false,
            sync,
            sync_ticket: None,
            last_sync: None,
            last_poll: 0.0,
            event_dirty: false,
            message: None,
            tz_offset_secs: chrono::Local::now().offset().local_minus_utc(),
            header: None,
            overview: None,
            plan: None,
            alerts: None,
            chart_hover: None,
            tree: TreeState::default(),
            alloc: None,
            peers: PeersForm::default(),
            flat: false,
            sessions: None,
            session_sel: None,
            detail: None,
            projects: None,
            models: None,
            machines: None,
            compute: None,
            compute_at: 0.0,
            explore: Explore::default(),
            efficiency_group: Dim::Project,
            efficiency: None,
            efficiency_error: None,
            efficiency_sel: None,
            dark: None,
            settings: Settings::default(),
            settings_path: None,
            source,
            login_item: None,
            jobs: crate::jobs::Jobs::default(),
        }
    }

    /// Start from saved settings: their range and appearance.
    pub fn with_settings(&mut self, settings: Settings, path: Option<PathBuf>) {
        self.range = settings.range();
        self.dark = settings.appearance.dark();
        let flag = self.jobs.flag.clone();
        self.jobs.configure(flag, &settings.jobs_orchestrator);
        self.settings = settings;
        self.settings_path = path;
    }

    /// A sync is running: a local scan, or a Refresh's pull and poll.
    pub fn syncing(&self) -> bool {
        self.scanning || self.sync_ticket.is_some()
    }

    /// The Refresh icon turns: a sync runs, or its last turn has not ended.
    pub fn spinning(&self) -> bool {
        self.syncing() || self.spin_from.is_some_and(|t| t.elapsed() < MIN_SPIN)
    }

    /// Jobs sent so far (each takes a generation).
    #[cfg(test)]
    pub fn jobs_sent(&self) -> u64 {
        self.generation
    }

    /// No job is in flight (headless loads answer every job at once).
    #[cfg(test)]
    pub fn idle(&self) -> bool {
        self.pending.is_empty() && !self.scanning
    }

    pub fn is_pending(&self, slot: Slot) -> bool {
        self.pending.contains_key(&slot)
    }

    pub fn info(&mut self, text: impl Into<String>) {
        self.message = Some(Message {
            text: text.into(),
            error: false,
            at: Instant::now(),
        });
    }

    pub fn error(&mut self, text: impl Into<String>) {
        self.message = Some(Message {
            text: text.into(),
            error: true,
            at: Instant::now(),
        });
    }

    pub fn from(&self) -> Option<DateTime<Utc>> {
        self.range.from(Utc::now())
    }

    fn job(&mut self, job: Job) -> (u64, Job) {
        self.generation += 1;
        self.pending.insert(job.slot(), self.generation);
        (self.generation, job)
    }

    /// The chart's resolution: hours for a one-day range, else days.
    fn chart_bucket(&self) -> Bucket {
        if self.range == Range::Day {
            Bucket::Hour
        } else {
            Bucket::Day
        }
    }

    /// What every view needs: totals and names, and allocation states.
    fn common(&self) -> Vec<(Slot, String, Job)> {
        vec![
            (
                Slot::Header,
                self.range.label().into(),
                Job::Header { from: self.from() },
            ),
            (
                Slot::Alerts,
                String::new(),
                Job::Alerts {
                    tz_offset_secs: self.tz_offset_secs,
                },
            ),
        ]
    }

    /// The panels a view shows: each slot, what its answer depends on
    /// (never the clock), and the job that loads it.
    fn wants(&self, v: View) -> Vec<(Slot, String, Job)> {
        let from = self.from();
        let tz = self.tz_offset_secs;
        let r = self.range.label().to_string();
        match v {
            View::Overview => vec![
                (
                    Slot::Overview,
                    r.clone(),
                    Job::Overview {
                        from,
                        tz_offset_secs: tz,
                        bucket: self.chart_bucket(),
                    },
                ),
                (Slot::Plan, r, Job::Plan { from }),
            ],
            View::Sessions => {
                let mut w = vec![
                    (Slot::Tree, r.clone(), Job::Tree { from }),
                    (
                        Slot::Sessions,
                        r,
                        Job::Sessions {
                            from,
                            live: false,
                            filter: Vec::new(),
                        },
                    ),
                ];
                if let Some((provider, id)) = self.session_sel.clone() {
                    w.push((
                        Slot::SessionDetail,
                        format!("{provider}:{id}"),
                        Job::SessionDetail { provider, id },
                    ));
                }
                w
            }
            View::Projects => vec![(Slot::Projects, r, Job::Projects { from })],
            View::Models => vec![(Slot::Models, r, Job::Models { from })],
            View::Machines => vec![(Slot::Machines, r, Job::Machines { from })],
            View::Compute => vec![(
                Slot::Compute,
                String::new(),
                Job::Compute {
                    history_secs: tracti_view::compute::HISTORY_SECS,
                },
            )],
            View::Explore => {
                let query = self.explore.query(from, tz);
                let key = format!(
                    "{r}|{:?}|{:?}|{:?}",
                    query.group_by, query.filter, query.bucket
                );
                let mut w = vec![(Slot::Explore, key, Job::Explore { query })];
                if let Some((d, _)) = &self.explore.picker {
                    let query = self.explore.values_query(*d, from);
                    let key = format!("{r}|{:?}|{:?}", query.group_by, query.filter);
                    w.push((Slot::ExploreValues, key, Job::ExploreValues { query }));
                }
                w
            }
            View::Efficiency => {
                let mut group_by = vec![self.efficiency_group];
                if matches!(self.efficiency_group, Dim::Session | Dim::Account) {
                    group_by.push(Dim::Provider);
                }
                let query = EfficiencyQuery {
                    from,
                    to: None,
                    group_by,
                    filter: Vec::new(),
                    limit: Some(500),
                };
                let key = format!("{r}|{:?}", self.efficiency_group);
                vec![(Slot::Efficiency, key, Job::Efficiency { query })]
            }
            View::Jobs | View::Settings => Vec::new(),
        }
    }

    /// The jobs among `wants` whose data isn't fresh, marked as loading.
    fn stale(&mut self, wants: Vec<(Slot, String, Job)>) -> Vec<(u64, Job)> {
        let mut jobs = Vec::new();
        for (slot, key, job) in wants {
            if self.fresh.is_fresh(slot, &key) {
                continue;
            }
            self.fresh.mark(slot, key);
            jobs.push(self.job(job));
        }
        jobs
    }

    /// Load what the current view lacks, then preload every other view in
    /// the background. A view whose data is fresh asks for nothing, so
    /// switching to it is instant.
    pub fn load(&mut self) {
        let mut wants = self.common();
        wants.extend(self.wants(self.view));
        let jobs = self.stale(wants);
        self.send(Request::jobs(jobs));
        let mut rest = Vec::new();
        for v in View::ALL {
            if v != self.view {
                rest.extend(self.wants(v));
            }
        }
        let jobs = self.stale(rest);
        self.send(Request {
            jobs,
            background: true,
            ..Default::default()
        });
    }

    /// New data may have landed: every panel is stale; load again.
    pub fn invalidate(&mut self) {
        self.fresh.bump();
        self.load();
    }

    /// Rescan this machine's logs (local mode; the reply reloads), or
    /// just reload (a remote server, or `rescan` false).
    pub fn refresh(&mut self, rescan: bool) {
        if rescan && self.can_rescan {
            if !self.scanning {
                self.scanning = true;
                self.spin_from = Some(Instant::now());
                self.send(Request {
                    rescan: true,
                    ..Default::default()
                });
            }
        } else {
            self.invalidate();
        }
    }

    /// Refresh: pull peers and poll plan meters now, rescan, reload.
    pub fn sync_now(&mut self) {
        if let Some(sync) = &self.sync {
            self.sync_ticket = Some(sync.trigger());
            self.spin_from = Some(Instant::now());
        }
        if self.view == View::Jobs {
            self.jobs.refresh();
            self.take_jobs_messages();
        }
        self.refresh(true);
    }

    /// Send a request to the worker, or answer it here (headless).
    pub fn send(&mut self, req: Request) {
        if req.jobs.is_empty() && !req.rescan {
            return;
        }
        if let Some(tx) = &self.tx {
            if tx.send(req).is_err() {
                self.error("the API worker stopped; restart the app");
            }
            return;
        }
        let Some(api) = self.api.clone() else { return };
        let (_, jobs) = worker::coalesce([req]);
        for (slot, generation, job) in jobs {
            let result = worker::execute(api.as_ref(), &job);
            self.apply(Reply {
                slot,
                generation,
                result,
            });
        }
    }

    pub fn set_view(&mut self, v: View) {
        if self.view != v {
            if self.view == View::Settings {
                // Never keep a typed credential once Settings closes.
                self.jobs.credential.clear();
            }
            self.view = v;
            self.alloc = None;
            if v == View::Settings {
                self.check_login_item();
                self.jobs.check_credential();
            }
            if v == View::Jobs {
                self.jobs.refresh();
                self.take_jobs_messages();
            }
            self.load();
        }
    }

    pub fn set_range(&mut self, r: Range) {
        if self.range != r {
            self.range = r;
            self.chart_hover = None;
            self.load();
        }
    }

    /// Apply a worker reply; stale replies (superseded jobs) are dropped.
    pub fn apply(&mut self, reply: Reply) {
        if reply.slot == Slot::Scan {
            self.scanning = false;
            let rows = match reply.result {
                Ok(Payload::Scanned(n)) => n,
                Ok(_) => 0,
                Err(e) => {
                    self.error(e);
                    // (A failed scan may have stored part of its rows.)
                    1
                }
            };
            if self.sync_ticket.is_none() {
                self.last_sync = Some(Instant::now());
            }
            // Nothing new: keep what is shown, unless it has aged.
            if self.fresh.after_sync(rows, tracti_view::cache::MAX_AGE) {
                self.load();
            }
            return;
        }
        if reply.slot == Slot::Edit {
            self.apply_edit(reply.generation, reply.result);
            return;
        }
        if self.pending.get(&reply.slot) != Some(&reply.generation) {
            return;
        }
        self.pending.remove(&reply.slot);
        let payload = match reply.result {
            Ok(p) => p,
            Err(e) => {
                self.fresh.forget(reply.slot);
                if matches!(reply.slot, Slot::Peers | Slot::PeerProbe) {
                    self.peers.searching &= reply.slot != Slot::Peers;
                    self.peers.checking &= reply.slot != Slot::PeerProbe;
                    self.peers.error = Some(e);
                    return;
                }
                if reply.slot == Slot::Efficiency {
                    self.efficiency_error = Some(e);
                    self.efficiency = None;
                } else {
                    self.error(e);
                }
                return;
            }
        };
        match payload {
            Payload::Header(h) => {
                self.header = Some(*h);
                if !self.initial_scan_sent && self.tx.is_some() {
                    // Stored data first, then a scan for anything new.
                    self.initial_scan_sent = true;
                    self.refresh(true);
                }
            }
            Payload::Overview(o) => self.overview = Some(*o),
            Payload::Plan(p) => self.plan = Some(*p),
            Payload::Alerts(a) => self.alerts = Some(*a),
            Payload::Tree(t) => self.tree.set_root(*t),
            Payload::Sessions(list) => {
                if self.session_sel.is_none()
                    && let Some(s) = list.first()
                {
                    self.session_sel = Some((s.provider, s.session_id.clone()));
                    self.sessions = Some(list);
                    self.load();
                } else {
                    self.sessions = Some(list);
                }
            }
            Payload::SessionDetail(d) => {
                if self.session_sel.as_ref()
                    == Some(&(d.session.provider, d.session.session_id.clone()))
                {
                    self.detail = Some(*d);
                }
            }
            Payload::Projects(p) => self.projects = Some(*p),
            Payload::Models(m) => self.models = Some(*m),
            Payload::Machines(m) => self.machines = Some(*m),
            Payload::Compute(c) => self.compute = Some(*c),
            Payload::Explore(e) => self.explore.data = Some(*e),
            Payload::ExploreValues(e) => self.explore.picker_data = Some(*e),
            Payload::Efficiency(e) => {
                self.efficiency = Some(*e);
                self.efficiency_error = None;
            }
            Payload::Peers(list) => {
                self.peers.searching = false;
                self.peers.candidates = Some(list);
            }
            Payload::PeerProbe(checked) => {
                self.peers.checking = false;
                // Only if the field still says what was checked.
                if self.peers.address.text.trim() == checked.0.ssh {
                    self.peers.checked = Some(*checked);
                }
            }
            Payload::AllocationSaved(_)
            | Payload::AllocationDeleted(_)
            | Payload::PeerAdded(_)
            | Payload::PeerRemoved(_)
            | Payload::Scanned(_) => {}
        }
    }

    fn apply_edit(&mut self, generation: u64, result: Result<Payload, String>) {
        if self.peers.edits.remove(&generation).is_some() {
            self.apply_peer_edit(result);
            return;
        }
        let ours = self
            .alloc
            .as_ref()
            .is_some_and(|f| f.saving == Some(generation));
        match result {
            Ok(Payload::AllocationSaved(a)) => {
                if ours {
                    self.alloc = None;
                }
                self.info(format!(
                    "{} allocation saved: {}",
                    a.window,
                    tracti_view::plan::limit_text(&a.limit)
                ));
            }
            Ok(Payload::AllocationDeleted(k)) => {
                if ours {
                    self.alloc = None;
                }
                self.info(format!("{} allocation removed", k.window))
            }
            Ok(_) => {}
            Err(e) => {
                if ours && let Some(f) = self.alloc.as_mut() {
                    f.saving = None;
                    f.error = Some(e.clone());
                }
                self.error(e);
            }
        }
        // Allocation markers (header, overview, tree) follow the edit.
        self.fresh.forget(Slot::Alerts);
        self.fresh.forget(Slot::Tree);
        self.load();
    }

    /// A peer was added or removed: the config changed, and the pull loop
    /// reads it again on its next pass, which an add runs now.
    fn apply_peer_edit(&mut self, result: Result<Payload, String>) {
        let added = match result {
            Ok(Payload::PeerAdded(c)) => {
                self.info(format!("Added {}: pulling its usage now", c.label));
                self.set_configured(&c.target, true);
                if self.peers.address.text.trim() == c.target {
                    self.peers.address = TextEdit::default();
                    self.peers.checked = None;
                }
                true
            }
            Ok(Payload::PeerRemoved(k)) => {
                self.info(format!(
                    "Removed {}; its usage so far stays",
                    self.peer_name(&k.ssh)
                ));
                self.set_configured(&k.ssh, false);
                false
            }
            Ok(_) => false,
            Err(e) => {
                self.peers.error = Some(e.clone());
                self.error(e);
                return;
            }
        };
        self.peers.error = None;
        for slot in [Slot::Header, Slot::Machines, Slot::Compute] {
            self.fresh.forget(slot);
        }
        if added && self.sync.is_some() {
            self.sync_now();
        } else {
            self.load();
        }
    }

    fn set_configured(&mut self, target: &str, configured: bool) {
        for c in self.peers.candidates.iter_mut().flatten() {
            if c.target == target {
                c.configured = configured;
            }
        }
    }

    /// The machine name a peer reported, else its destination.
    pub fn peer_name(&self, ssh: &str) -> String {
        self.header
            .as_ref()
            .and_then(|h| h.status.peers.iter().find(|p| p.peer == ssh))
            .and_then(|p| p.machine.clone())
            .unwrap_or_else(|| ssh.to_string())
    }

    /// Showing another machine's `tracti serve`: peers are its own business.
    pub fn is_remote(&self) -> bool {
        self.header
            .as_ref()
            .is_some_and(|h| h.status.source == tracti_model::DataSource::Server)
    }

    /// Look for machines (configured, tailnet, `~/.ssh/config`) and check
    /// each over SSH.
    pub fn find_peers(&mut self) {
        if self.is_remote() || self.peers.searching {
            return;
        }
        self.peers.searching = true;
        self.peers.error = None;
        let job = self.job(Job::DiscoverPeers(DiscoverQuery {
            probe: true,
            all: self.peers.all,
        }));
        self.send(Request::jobs(vec![job]));
    }

    pub fn toggle_all_peers(&mut self) {
        self.peers.all = !self.peers.all;
        if self.peers.candidates.is_some() {
            self.find_peers();
        }
    }

    /// Check the destination typed in.
    pub fn check_address(&mut self) {
        let ssh = self.peers.address.text.trim().to_string();
        if ssh.is_empty() || self.is_remote() {
            return;
        }
        self.peers.checking = true;
        self.peers.checked = None;
        self.peers.error = None;
        let job = self.job(Job::ProbePeer(PeerInput { ssh, command: None }));
        self.send(Request::jobs(vec![job]));
    }

    /// Put a candidate's destination in the field, to change its user.
    pub fn edit_address(&mut self, target: &str) {
        let mut edit = TextEdit::default();
        edit.text = target.to_string();
        edit.anchor = edit.text.len();
        edit.focus = edit.text.len();
        self.peers.address = edit;
        self.peers.checked = None;
    }

    pub fn add_address(&mut self) {
        let ssh = self.peers.address.text.trim().to_string();
        if !ssh.is_empty() {
            self.add_peer(ssh);
        }
    }

    pub fn add_peer(&mut self, ssh: String) {
        self.peer_edit(ssh.clone(), Job::AddPeer(PeerInput { ssh, command: None }));
    }

    pub fn remove_peer(&mut self, ssh: String) {
        self.peer_edit(ssh.clone(), Job::RemovePeer(PeerKey { ssh }));
    }

    fn peer_edit(&mut self, target: String, job: Job) {
        if self.is_remote() || self.peers.busy(&target) {
            return;
        }
        self.generation += 1;
        let g = self.generation;
        self.peers.edits.insert(g, target);
        self.send(Request::jobs(vec![(g, job)]));
    }

    // ------------------------------------------------------------ sessions

    pub fn toggle_flat(&mut self) {
        self.flat = !self.flat;
        self.alloc = None;
    }

    pub fn select_session(&mut self, provider: Provider, id: String) {
        self.session_sel = Some((provider, id));
        self.detail = None;
        self.load();
    }

    /// Move the flat list's selection by `by` rows.
    pub fn move_session(&mut self, by: isize) {
        let Some(list) = &self.sessions else { return };
        if list.is_empty() {
            return;
        }
        let cur = self
            .session_sel
            .as_ref()
            .and_then(|(p, id)| {
                list.iter()
                    .position(|s| s.provider == *p && s.session_id == *id)
            })
            .unwrap_or(0) as isize;
        let i = (cur + by).clamp(0, list.len() as isize - 1) as usize;
        let s = &list[i];
        let (p, id) = (s.provider, s.session_id.clone());
        self.select_session(p, id);
    }

    pub fn move_tree(&mut self, by: isize) {
        let n = self.tree.rows.len();
        if n == 0 {
            return;
        }
        let cur = self.tree.selected.unwrap_or(0) as isize;
        self.tree.selected = Some((cur + by).clamp(0, n as isize - 1) as usize);
        self.alloc = None;
    }

    /// Explore the selected tree node: filtered by it, grouped one level down.
    pub fn explore_tree_node(&mut self, i: usize) {
        match self.tree.filters_for(i) {
            Ok((filters, kind)) => {
                self.explore.filters = filters;
                self.explore.group_by = explore_group_for(kind);
                self.explore.bucket = None;
                self.explore.data = None;
                self.set_view(View::Explore);
            }
            Err(e) => self.error(e),
        }
    }

    // --------------------------------------------------------- allocations

    pub fn allocations_of(&self, id: &NodeId) -> Vec<&Allocation> {
        self.alerts
            .as_ref()
            .map(|a| a.allocations.iter().filter(|x| x.node == *id).collect())
            .unwrap_or_default()
    }

    pub fn open_alloc(&mut self) {
        let Some(node) = self.tree.selected_node() else {
            return;
        };
        let Some(id) = node.id.clone() else {
            self.error("this node can't take an allocation");
            return;
        };
        self.begin_alloc(id, AllocWindow::Weekly, false);
    }

    pub fn begin_alloc(&mut self, node: NodeId, window: AllocWindow, removing: bool) {
        if self
            .alloc
            .as_ref()
            .is_some_and(|draft| draft.saving.is_some())
        {
            return;
        }
        if self.tree.selected_node().and_then(|n| n.id.as_ref()) != Some(&node) {
            return;
        }
        let original = self
            .alerts
            .as_ref()
            .and_then(|a| a.allocation(&node, window))
            .cloned();
        if removing && original.is_none() {
            return;
        }
        let amount = original
            .as_ref()
            .map(|a| a.limit.to_string())
            .unwrap_or_default();
        self.alloc = Some(AllocForm {
            node,
            window,
            original,
            removing,
            limit: TextEdit::new(amount),
            error: None,
            saving: None,
        });
    }

    pub fn set_alloc_window(&mut self, w: AllocWindow) {
        if let Some(f) = &self.alloc
            && !f.removing
            && f.saving.is_none()
            && f.window != w
        {
            self.begin_alloc(f.node.clone(), w, false);
        }
    }

    /// A refresh can remove or reorder rows without a selection event.
    /// Never let the visible target or value diverge from the draft.
    pub fn alloc_problem(&self, f: &AllocForm) -> Option<&'static str> {
        worker::allocation_problem(
            self.tree.selected_node(),
            self.alerts.as_ref(),
            &f.node,
            f.window,
            f.original.as_ref(),
        )
    }

    pub fn save_alloc(&mut self) {
        self.submit_alloc(false);
    }

    pub fn confirm_remove_alloc(&mut self) {
        self.submit_alloc(true);
    }

    fn submit_alloc(&mut self, removing: bool) {
        let Some(f) = self.alloc.as_ref() else { return };
        if f.removing != removing || f.saving.is_some() || self.alloc_problem(f).is_some() {
            return;
        }
        if self.is_pending(Slot::Tree)
            || self.is_pending(Slot::Alerts)
            || !self.fresh.is_fresh(Slot::Alerts, "")
            || !self.fresh.is_fresh(Slot::Tree, self.range.label())
        {
            self.error("Refresh the limits and try again.");
            return;
        }
        if f.removing {
            return self.send_alloc(Job::DeleteAllocation(AllocationKey {
                node: f.node.clone(),
                window: f.window,
            }));
        }
        let text = f.limit.text.trim().to_string();
        let limit: Limit = match text.parse() {
            Ok(l) => l,
            Err(_) => {
                if let Some(f) = self.alloc.as_mut() {
                    f.error = Some("a limit is `$50` or `20%`".into());
                }
                return;
            }
        };
        if matches!(limit, Limit::Percent(_))
            && !matches!(f.window, AllocWindow::FiveHour | AllocWindow::Weekly)
        {
            if let Some(f) = self.alloc.as_mut() {
                f.error = Some("percent limits are for the 5h and weekly windows".into());
            }
            return;
        }
        let input = AllocationInput {
            node: f.node.clone(),
            window: f.window,
            limit,
            note: None,
        };
        self.send_alloc(Job::PutAllocation(input));
    }

    fn send_alloc(&mut self, job: Job) {
        self.generation += 1;
        let g = self.generation;
        if let Some(f) = self.alloc.as_mut() {
            f.saving = Some(g);
            f.error = None;
        }
        self.send(Request::jobs(vec![(g, job)]));
    }

    // -------------------------------------------------------------- explore

    pub fn explore_toggle(&mut self, d: Dim) {
        self.explore.toggle(d);
        self.load();
    }

    pub fn explore_drill(&mut self, i: usize) {
        let Some(row) = self
            .explore
            .data
            .as_ref()
            .and_then(|d| d.table.rows.get(i))
            .cloned()
        else {
            return;
        };
        match self.explore.drill(&row) {
            Ok(()) => self.load(),
            Err(e) => self.error(e),
        }
    }

    pub fn explore_pop(&mut self) {
        if self.explore.filters.pop().is_some() {
            self.load();
        }
    }

    pub fn explore_remove(&mut self, i: usize) {
        if i < self.explore.filters.len() {
            self.explore.filters.remove(i);
            self.load();
        }
    }

    pub fn explore_clear(&mut self) {
        if !self.explore.filters.is_empty() {
            self.explore.filters.clear();
            self.load();
        }
    }

    pub fn open_picker(&mut self, d: Dim) {
        self.explore.filter_menu = false;
        self.explore.picker = Some((d, TextEdit::new("")));
        self.explore.picker_data = None;
        self.fresh.forget(Slot::ExploreValues);
        self.load();
    }

    /// The picker's values narrowed by its text, with their cost.
    pub fn picker_matches(&self) -> Vec<(NodeId, String, f64)> {
        let (Some((d, text)), Some(data)) = (&self.explore.picker, &self.explore.picker_data)
        else {
            return Vec::new();
        };
        let needle = text.text.to_lowercase();
        data.table
            .rows
            .iter()
            .filter_map(|r| {
                let id = node_for(&r.key, *d)?;
                let v = r.key.get(d).cloned().unwrap_or_default();
                let name = self.dim_value(*d, &v, Some(data));
                name.to_lowercase()
                    .contains(&needle)
                    .then(|| (id, name, r.cost.total()))
            })
            .collect()
    }

    pub fn pick(&mut self, id: NodeId) {
        if let Some((d, _)) = self.explore.picker.take() {
            self.explore.filter_by(d, id);
            self.explore.picker_data = None;
            self.load();
        }
    }

    // ------------------------------------------------------------- settings

    fn save_settings(&mut self) {
        if let Some(path) = self.settings_path.clone()
            && let Err(e) = self.settings.save(&path)
        {
            self.error(format!("can't save settings: {e:#}"));
        }
    }

    pub fn set_appearance(&mut self, a: Appearance) {
        self.settings.appearance = a;
        self.dark = a.dark();
        self.save_settings();
    }

    pub fn set_start_range(&mut self, r: Range) {
        self.settings.range = r.label().into();
        self.save_settings();
    }

    pub fn toggle_auto_update(&mut self) {
        let on = !self.settings.auto_update;
        if on && !self.updates.supported() {
            return;
        }
        self.settings.include_cli = Some(self.settings.include_cli());
        self.settings.auto_update = on;
        if let Some(path) = &self.settings_path
            && let Err(e) = self.settings.save(path)
        {
            self.error(format!("can't save settings: {e:#}"));
            if on {
                self.settings.auto_update = false;
                return;
            }
        }
        self.updates.set_auto(on);
    }

    pub fn set_channel(&mut self, channel: tracti_model::UpdateChannel) {
        if !self.updates.supported()
            || self.updates.installed.is_some()
            || self.settings.channel == channel
        {
            return;
        }
        // An auto-update consent applies to one channel. Preserve an old
        // desktop-only selection even when its implicit default would change.
        let mut next = self.settings.clone();
        next.channel = channel;
        next.include_cli = Some(self.settings.include_cli());
        next.auto_update = false;
        if let Some(path) = &self.settings_path
            && let Err(e) = next.save(path)
        {
            self.error(format!("can't save settings: {e:#}"));
            return;
        }
        if self.settings.auto_update {
            self.info("Auto-update turned off. Enable it again for this channel.");
        }
        self.settings = next;
        self.updates
            .selection_changed(self.settings.include_cli(), channel);
    }

    pub fn toggle_include_cli(&mut self) {
        let on = !self.settings.include_cli();
        self.settings.include_cli = Some(on);
        if let Some(path) = &self.settings_path
            && let Err(e) = self.settings.save(path)
        {
            self.error(format!("can't save settings: {e:#}"));
            if on {
                self.settings.include_cli = Some(false);
                return;
            }
        }
        self.updates.selection_changed(on, self.settings.channel);
    }

    pub fn set_refresh_secs(&mut self, secs: u64) {
        self.settings.refresh_secs = secs;
        self.save_settings();
    }

    /// Ask the OS whether the app launches at login.
    pub fn check_login_item(&mut self) {
        if !self.headless {
            self.login_item = Some(rune::login_item_status());
        }
    }

    pub fn toggle_login_item(&mut self) {
        let on = !self.login_item.is_some_and(|s| s.is_enabled());
        match rune::set_login_item(on) {
            Ok(status) => self.login_item = Some(status),
            Err(e) => self.error(format!("can't change launch at login: {e:?}")),
        }
    }

    // ----------------------------------------------------------------- jobs

    /// Messages the Jobs state left for the message line.
    pub fn take_jobs_messages(&mut self) {
        for (text, error) in std::mem::take(&mut self.jobs.messages) {
            if error {
                self.error(text);
            } else {
                self.info(text);
            }
        }
    }

    pub fn select_job(&mut self, id: tracti_model::jobs::JobId) {
        self.jobs.select(id);
        self.take_jobs_messages();
    }

    pub fn confirm_cancel_job(&mut self) {
        self.jobs.confirm_cancel();
        self.take_jobs_messages();
    }

    /// Settings › Jobs: save the orchestrator typed in and use it (unless
    /// `--jobs` chose one for this run). The one `jobs.toml` names is not
    /// copied into `desktop.toml`: it stays the default.
    pub fn save_jobs_orchestrator(&mut self) {
        let typed = self.jobs.field.text.clone();
        self.settings.jobs_orchestrator = self.jobs.choose(&typed);
        self.save_settings();
        if self.view == View::Jobs {
            self.jobs.refresh();
        }
        if self.view == View::Settings {
            self.jobs.check_credential();
        }
        self.take_jobs_messages();
        use crate::jobs::Source;
        self.info(match self.jobs.source() {
            Source::Shared => "Jobs orchestrator: as jobs.toml says",
            _ if self.settings.jobs_orchestrator.is_empty() => "Jobs orchestrator cleared",
            _ => "Jobs orchestrator saved",
        });
    }

    /// Settings › Jobs › Credential: save what was typed for the
    /// orchestrator in use, through the shared library; the field is
    /// wiped either way.
    pub fn save_jobs_credential(&mut self) {
        self.jobs.save_credential(&crate::backend::save_credential);
        self.take_jobs_messages();
    }

    // --------------------------------------------------------------- labels

    pub fn project_name(&self, id: &str) -> String {
        if id == "unassigned" || id.is_empty() {
            return "no project".into();
        }
        self.header
            .as_ref()
            .and_then(|h| h.project_names.get(id))
            .cloned()
            .unwrap_or_else(|| id.to_string())
    }

    pub fn account_name(&self, id: &str) -> String {
        let Some(id) = tracti_model::ids::account_id(id) else {
            return "no account".into();
        };
        self.header
            .as_ref()
            .and_then(|h| h.accounts.iter().find(|a| a.account_id == id))
            .map(tracti_view::nav::account_label)
            .unwrap_or_else(|| tracti_view::fmt::short_id(id))
    }

    /// A value of `d` as shown: project and account names, session titles,
    /// pane labels.
    pub fn dim_value(&self, d: Dim, v: &str, titles: Option<&ExploreData>) -> String {
        match d {
            Dim::Project => self.project_name(v),
            Dim::Account => self.account_name(v),
            Dim::Session => {
                let t = titles
                    .or(self.explore.data.as_ref())
                    .and_then(|e| e.session_titles.get(v))
                    .or_else(|| {
                        self.efficiency
                            .as_ref()
                            .and_then(|e| e.session_titles.get(v))
                    });
                match t {
                    Some(t) => tracti_view::fmt::one_line(t),
                    None => tracti_view::fmt::short_id(v),
                }
            }
            Dim::Branch if v.is_empty() => "–".into(),
            Dim::Tag if v.is_empty() => "(untagged)".into(),
            Dim::Pane if v.is_empty() => "(no pane)".into(),
            Dim::Pane => self
                .explore
                .data
                .as_ref()
                .and_then(|d| d.table.label(Dim::Pane, v))
                .map(str::to_string)
                .unwrap_or_else(|| tracti_view::fmt::short_id(v)),
            _ => v.to_string(),
        }
    }

    /// A filter as a path level: `project tracti`, `claude`, `sess 1a2b3c`.
    pub fn filter_label(&self, id: &NodeId) -> String {
        match id {
            NodeId::Project(p) => format!("project {}", self.project_name(p)),
            NodeId::Account { account_id, .. } => self.account_name(account_id),
            NodeId::Session { session_id, .. } => {
                format!("session {}", self.dim_value(Dim::Session, session_id, None))
            }
            NodeId::Provider(p) => format!("provider {p}"),
            NodeId::Machine(m) => format!("machine {m}"),
            NodeId::Model(m) => format!("model {m}"),
            NodeId::Tag(t) => format!("tag {t}"),
            NodeId::Pane(b) => format!("pane {}", self.dim_value(Dim::Pane, b, None)),
            other => other.to_string(),
        }
    }

    // ------------------------------------------------------------ the frame

    /// Drain replies and events, and refresh on a timer. Called at the
    /// start of every frame; true when anything changed.
    pub fn poll(&mut self, t: f64) -> bool {
        let mut changed = self
            .updates
            .poll(self.settings.auto_update, self.settings.include_cli());
        let replies: Vec<Reply> = self
            .replies
            .as_ref()
            .map(|r| r.try_iter().collect())
            .unwrap_or_default();
        for r in replies {
            self.apply(r);
            changed = true;
        }
        if let Some(rx) = &self.events {
            loop {
                match rx.try_recv() {
                    Ok(_) => self.event_dirty = true,
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        self.events = None;
                        self.events_live = false;
                        changed = true;
                        break;
                    }
                }
            }
        }
        if self.jobs.poll(t, self.view == View::Jobs) {
            changed = true;
        }
        if !self.jobs.messages.is_empty() {
            self.take_jobs_messages();
            changed = true;
        }
        // Resource samples send no events: reload them on a timer while
        // they are shown.
        if self.view == View::Compute
            && !self.is_pending(Slot::Compute)
            && t - self.compute_at >= tracti_view::compute::RELOAD_EVERY.as_secs_f64()
        {
            self.compute_at = t;
            self.fresh.forget(Slot::Compute);
            self.load();
            changed = true;
        }
        if self.tx.is_some() {
            // Rows a pull or poll stored: reload, unless a scan will.
            if self.event_dirty && !self.scanning {
                self.event_dirty = false;
                self.invalidate();
                changed = true;
            }
            let every = self.settings.refresh_secs as f64;
            if every > 0.0 && t - self.last_poll >= every {
                self.last_poll = t;
                if !self.syncing() {
                    self.refresh(true);
                    changed = true;
                }
            }
            if let (Some(ticket), Some(sync)) = (self.sync_ticket, &self.sync)
                && sync.is_done(ticket)
            {
                self.sync_ticket = None;
                if !self.scanning {
                    self.last_sync = Some(Instant::now());
                }
                changed = true;
            }
        }
        // The icon finishes its turn after a quick sync.
        if let Some(t) = self.spin_from
            && !self.syncing()
            && t.elapsed() >= MIN_SPIN
        {
            self.spin_from = None;
            changed = true;
        }
        if let Some(m) = &self.message
            && m.at.elapsed().as_secs() >= 6
        {
            self.message = None;
            changed = true;
        }
        changed
    }
}
