//! UI state and input handling, kept apart from rendering so it can be
//! tested without a terminal. Key handlers return [`Request`]s for the API
//! worker; replies come back through [`App::apply`].

use crate::fmt;
use crate::worker::{
    AlertsData, ComputeData, EfficiencyData, ExploreData, HeaderData, Job, MachinesData,
    ModelsData, OverviewData, Payload, PlanData, ProjectsData, Reply, Request, SessionDetail, Slot,
};
use chrono::{DateTime, Utc};
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind,
};
use ratatui::widgets::TableState;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::time::Instant;
use tracti_model::{
    Account, AllocWindow, Allocation, AllocationInput, AllocationKey, Bucket, Dim, EfficiencyQuery,
    EfficiencyRow, Limit, NodeId, Provider, Session, TreeNode, TreeNodeKind, UsageQuery, UsageRow,
};
use tracti_view::cache::Freshness;
pub use tracti_view::nav::{
    EFFICIENCY_DIMS, EXPLORE_DIMS, Range, account_label, explore_group_for, next_dim, node_for,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Overview,
    /// Sessions as a tree (account → project → session → subagents, with
    /// allocations) or a flat list (with details); `v` switches.
    Sessions,
    Projects,
    /// Usage per model, with the providers each was used through.
    Models,
    Machines,
    Explore,
    Efficiency,
    Compute,
}

impl Tab {
    pub const ALL: [Tab; 8] = [
        Tab::Overview,
        Tab::Sessions,
        Tab::Projects,
        Tab::Models,
        Tab::Machines,
        Tab::Explore,
        Tab::Efficiency,
        Tab::Compute,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Tab::Overview => "Overview",
            Tab::Sessions => "Sessions",
            Tab::Projects => "Projects",
            Tab::Models => "Models",
            Tab::Machines => "Machines",
            Tab::Compute => "Compute Usage",
            Tab::Explore => "Explore",
            Tab::Efficiency => "Efficiency",
        }
    }

    pub fn index(self) -> usize {
        Tab::ALL.iter().position(|t| *t == self).unwrap_or(0)
    }

    fn offset(self, by: isize) -> Tab {
        let n = Tab::ALL.len() as isize;
        Tab::ALL[((self.index() as isize + by).rem_euclid(n)) as usize]
    }
}

/// A transient line in the status bar.
#[derive(Debug, Clone)]
pub struct Message {
    pub text: String,
    pub error: bool,
    pub at: Instant,
}

/// One visible row of the flattened tree.
#[derive(Debug, Clone, PartialEq)]
pub struct TreeRow {
    /// Child indices from the root.
    pub path: Vec<usize>,
    /// Stable key (ids along the path), survives refreshes.
    pub key: String,
    pub depth: usize,
    pub has_children: bool,
    pub expanded: bool,
}

/// The allocation form opened with `a` in the Tree tab.
#[derive(Debug, Clone, PartialEq)]
pub struct AllocForm {
    pub node: NodeId,
    pub window: AllocWindow,
    original: Option<Allocation>,
    /// The limit as typed: `$50`, `50` or `20%`.
    pub input: String,
    /// The text was typed (not prefilled), so changing the window keeps it.
    pub edited: bool,
    /// The generation of the put in flight; the form closes when it lands.
    pub saving: Option<u64>,
}

/// The delete prompt opened with `x` in the Tree tab.
#[derive(Debug, Clone, PartialEq)]
pub struct AllocDelete {
    pub node: NodeId,
    /// The node's allocations, in window order (at least one).
    pub choices: Vec<Allocation>,
    pub index: usize,
}

/// An allocation edit in progress; while open it takes every key.
#[derive(Debug, Clone, PartialEq)]
pub enum TreeEdit {
    Form(AllocForm),
    Delete(AllocDelete),
}

impl TreeEdit {
    pub fn target(&self) -> (&NodeId, AllocWindow, Option<&Allocation>) {
        match self {
            Self::Form(f) => (&f.node, f.window, f.original.as_ref()),
            Self::Delete(d) => {
                let a = &d.choices[d.index];
                (&d.node, a.window, Some(a))
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct TreeView {
    pub root: Option<TreeNode>,
    pub expanded: HashSet<String>,
    pub rows: Vec<TreeRow>,
    pub state: TableState,
    pub edit: Option<TreeEdit>,
    /// Nodes with allocations: a misc node among them stays listed even
    /// without an estimate.
    pub allocated: HashSet<NodeId>,
    seeded: bool,
}

/// A misc node is listed when it has an estimate (`~26% wk`, `≈$13`);
/// without one it would only say `?`.
fn misc_shown(n: &TreeNode, allocated: &HashSet<NodeId>) -> bool {
    n.kind != TreeNodeKind::Misc
        || n.plan.as_ref().is_some_and(|p| {
            (p.used_percent.is_some() && p.misc_percent.is_some()) || p.est_cost_usd.is_some()
        })
        || n.id.as_ref().is_some_and(|id| allocated.contains(id))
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

impl TreeView {
    pub fn node(&self, path: &[usize]) -> Option<&TreeNode> {
        let mut n = self.root.as_ref()?;
        for &i in path {
            n = n.children.get(i)?;
        }
        Some(n)
    }

    pub fn selected_row(&self) -> Option<&TreeRow> {
        self.state.selected().and_then(|i| self.rows.get(i))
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
        let mut rows = Vec::new();
        fn walk(
            n: &TreeNode,
            parent: &str,
            path: &mut Vec<usize>,
            (expanded, allocated): (&HashSet<String>, &HashSet<NodeId>),
            rows: &mut Vec<TreeRow>,
        ) {
            for (i, c) in n.children.iter().enumerate() {
                if !misc_shown(c, allocated) {
                    continue;
                }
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
                    walk(c, &key, path, (expanded, allocated), rows);
                }
                path.pop();
            }
        }
        if let Some(root) = &self.root {
            let sets = (&self.expanded, &self.allocated);
            walk(root, "", &mut Vec::new(), sets, &mut rows);
        }
        self.rows = rows;
        let idx = keep
            .and_then(|k| self.rows.iter().position(|r| r.key == k))
            .or_else(|| self.state.selected())
            .map(|i| i.min(self.rows.len().saturating_sub(1)));
        self.state.select(if self.rows.is_empty() {
            None
        } else {
            idx.or(Some(0))
        });
    }

    fn expand(&mut self) {
        let Some(row) = self.selected_row().cloned() else {
            return;
        };
        if !row.has_children {
            return;
        }
        if row.expanded {
            // Already open: step into the first child.
            if let Some(i) = self.state.selected() {
                self.state.select(Some((i + 1).min(self.rows.len() - 1)));
            }
        } else {
            self.expanded.insert(row.key);
            self.rebuild();
        }
    }

    fn collapse(&mut self) {
        let Some(row) = self.selected_row().cloned() else {
            return;
        };
        if row.expanded {
            self.expanded.remove(&row.key);
            self.rebuild();
        } else if row.path.len() > 1 {
            // Go to the parent.
            let parent = &row.path[..row.path.len() - 1];
            if let Some(i) = self.rows.iter().position(|r| r.path == parent) {
                self.state.select(Some(i));
            }
        }
    }

    fn set_all(&mut self, open: bool) {
        self.expanded.clear();
        if open {
            fn walk(n: &TreeNode, parent: &str, out: &mut HashSet<String>) {
                for c in &n.children {
                    let k = node_key(parent, c);
                    if !c.children.is_empty() {
                        walk(c, &k, out);
                        out.insert(k);
                    }
                }
            }
            if let Some(root) = &self.root {
                walk(root, "", &mut self.expanded);
            }
        }
        self.rebuild();
    }

    /// Filters that select the highlighted row.
    fn filters_for_selected(&self) -> Result<(Vec<NodeId>, TreeNodeKind), String> {
        let row = self.selected_row().ok_or("nothing selected")?;
        let node = self.node(&row.path).ok_or("nothing selected")?;
        tracti_view::nav::tree_filters(node, self.node(&row.path[..1]))
    }
}

/// Percent limits are shares of a plan window (the engine checks this too).
fn is_plan_window(w: AllocWindow) -> bool {
    matches!(w, AllocWindow::FiveHour | AllocWindow::Weekly)
}

fn cycle_window(w: AllocWindow, by: isize) -> AllocWindow {
    let all = AllocWindow::ALL;
    let i = all.iter().position(|x| *x == w).unwrap_or(0) as isize;
    all[(i + by).rem_euclid(all.len() as isize) as usize]
}

fn move_sel(state: &mut TableState, len: usize, by: isize) {
    if len == 0 {
        state.select(None);
        return;
    }
    let cur = state.selected().unwrap_or(0) as isize;
    state.select(Some((cur + by).clamp(0, len as isize - 1) as usize));
}

fn clamp_sel(state: &mut TableState, len: usize) {
    if len == 0 {
        state.select(None);
    } else {
        state.select(Some(state.selected().unwrap_or(0).min(len - 1)));
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DetailView {
    pub provider: Provider,
    pub id: String,
    pub data: Option<SessionDetail>,
}

#[derive(Debug, Default)]
pub struct SessionsView {
    pub list: Option<Vec<Session>>,
    pub live: bool,
    /// The flat list instead of the tree (the default).
    pub flat: bool,
    pub state: TableState,
    pub detail: Option<DetailView>,
}

impl SessionsView {
    pub fn selected(&self) -> Option<&Session> {
        self.list.as_ref()?.get(self.state.selected()?)
    }
}

#[derive(Debug, Default)]
pub struct ProjectsView {
    pub data: Option<ProjectsData>,
    pub state: TableState,
}

/// One line of the Models table: a model, or one provider under a model
/// used through several.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelLine {
    /// Index into [`ModelsData::models`].
    pub model: usize,
    /// Index into the model's `via`; `None` for the model's own line.
    pub via: Option<usize>,
}

#[derive(Debug, Default)]
pub struct ModelsView {
    pub data: Option<ModelsData>,
    pub state: TableState,
}

impl ModelsView {
    /// The table's lines: each model, then its providers when there are
    /// several (one provider is named on the model's line).
    pub fn lines(&self) -> Vec<ModelLine> {
        let Some(d) = &self.data else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (i, m) in d.models.iter().enumerate() {
            out.push(ModelLine {
                model: i,
                via: None,
            });
            if m.via.len() > 1 {
                out.extend((0..m.via.len()).map(|j| ModelLine {
                    model: i,
                    via: Some(j),
                }));
            }
        }
        out
    }

    /// Filters selecting the highlighted line: the model, and the
    /// provider on a provider line or where the model has only one.
    fn filters_for_selected(&self) -> Option<Vec<NodeId>> {
        let line = *self.lines().get(self.state.selected()?)?;
        let m = self.data.as_ref()?.models.get(line.model)?;
        let mut filters = Vec::new();
        let via = line.via.or((m.via.len() == 1).then_some(0));
        if let Some((p, _)) = via.and_then(|j| m.via.get(j)) {
            filters.push(NodeId::Provider(*p));
        }
        filters.push(NodeId::Model(m.model.clone()));
        Some(filters)
    }
}

#[derive(Debug)]
pub struct ExploreView {
    /// Grouping the user chose, in column order.
    pub group_by: Vec<Dim>,
    pub bucket: Option<Bucket>,
    pub filters: Vec<NodeId>,
    /// The dimension under the cursor (index into [`EXPLORE_DIMS`]):
    /// space groups by it, `/` filters by one of its values.
    pub cursor: usize,
    /// The `/` value picker, while open.
    pub picker: Option<ValuePicker>,
    pub data: Option<ExploreData>,
    pub state: TableState,
}

/// Explore's filter picker: the values of one dimension under the
/// current filters, narrowed by typing.
#[derive(Debug)]
pub struct ValuePicker {
    pub dim: Dim,
    pub text: String,
    pub data: Option<ExploreData>,
    /// Index into the matches.
    pub sel: usize,
}

impl ValuePicker {
    fn new(dim: Dim) -> ValuePicker {
        ValuePicker {
            dim,
            text: String::new(),
            data: None,
            sel: 0,
        }
    }
}

impl Default for ExploreView {
    fn default() -> Self {
        ExploreView {
            group_by: vec![Dim::Provider, Dim::Model],
            bucket: None,
            filters: Vec::new(),
            cursor: 0,
            picker: None,
            data: None,
            state: TableState::default(),
        }
    }
}

impl ExploreView {
    /// The query sent. Session and account values are only unique per
    /// provider, so provider is grouped too (hidden unless chosen) to make
    /// every row drillable.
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

    pub fn rows(&self) -> &[UsageRow] {
        self.data.as_ref().map_or(&[], |d| &d.table.rows)
    }

    /// The dimension under the cursor.
    pub fn cursor_dim(&self) -> Dim {
        EXPLORE_DIMS[self.cursor % EXPLORE_DIMS.len()].0
    }

    /// The picker's query: `d`'s values under the current filters.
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

    /// After filtering to one value of `d`, grouping by `d` says nothing:
    /// group one level down instead.
    fn regroup_after_filter(&mut self, d: Dim) {
        self.group_by.retain(|x| *x != d);
        if self.group_by.is_empty() {
            self.group_by.push(next_dim(d));
        }
    }

    fn toggle(&mut self, d: Dim) {
        if let Some(i) = self.group_by.iter().position(|x| *x == d) {
            self.group_by.remove(i);
        } else {
            self.group_by.push(d);
        }
    }

    fn cycle_bucket(&mut self) {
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

    /// Turn the selected row's key into filters and group by the next level.
    fn drill(&mut self) -> Result<(), String> {
        let row = self
            .state
            .selected()
            .and_then(|i| self.rows().get(i))
            .cloned()
            .ok_or("no row selected")?;
        if self.group_by.is_empty() {
            return Err("group by something first (← → then space)".into());
        }
        let mut added = Vec::new();
        let mut drilled = Vec::new();
        for d in self.group_by.clone() {
            if let Some(id) = node_for(&row.key, d) {
                added.push(id);
                drilled.push(d);
            }
        }
        if added.is_empty() {
            return Err(
                "this row can't be used as a filter (branches, untagged and no-pane rows have no node id)"
                    .into(),
            );
        }
        for id in added {
            self.add_filter(id);
        }
        self.group_by.retain(|d| !drilled.contains(d));
        if self.group_by.is_empty() {
            let last = *drilled.last().unwrap_or(&Dim::Provider);
            self.group_by.push(next_dim(last));
        }
        self.state.select(Some(0));
        Ok(())
    }
}

#[derive(Debug)]
pub struct EfficiencyView {
    /// One grouping at a time (default: project).
    pub group: Dim,
    pub data: Option<EfficiencyData>,
    /// Why the last load failed (e.g. a server without `/v1/efficiency`).
    pub error: Option<String>,
    pub state: TableState,
}

impl Default for EfficiencyView {
    fn default() -> Self {
        EfficiencyView {
            group: Dim::Project,
            data: None,
            error: None,
            state: TableState::default(),
        }
    }
}

impl EfficiencyView {
    /// The query sent. As in Explore, session and account values are only
    /// unique per provider, so provider is grouped too (hidden).
    pub fn query(&self, from: Option<DateTime<Utc>>) -> EfficiencyQuery {
        let mut group_by = vec![self.group];
        if matches!(self.group, Dim::Session | Dim::Account) {
            group_by.push(Dim::Provider);
        }
        EfficiencyQuery {
            from,
            to: None,
            group_by,
            filter: Vec::new(),
            limit: Some(500),
        }
    }

    pub fn rows(&self) -> &[EfficiencyRow] {
        self.data.as_ref().map_or(&[], |d| &d.table.rows)
    }

    pub fn selected(&self) -> Option<&EfficiencyRow> {
        self.rows().get(self.state.selected()?)
    }

    fn cycle(&mut self, by: isize) {
        let n = EFFICIENCY_DIMS.len() as isize;
        let i = EFFICIENCY_DIMS
            .iter()
            .position(|(d, _)| *d == self.group)
            .unwrap_or(0) as isize;
        self.group = EFFICIENCY_DIMS[(i + by).rem_euclid(n) as usize].0;
    }
}

pub struct App {
    pub tab: Tab,
    /// What each slot was loaded for, so a tab already loaded since the
    /// last sync shows at once, with no request.
    fresh: Freshness,
    /// Asks the background loop (peer pulls, meter polls) for a pass now;
    /// run on a manual refresh only.
    pub sync_now: Option<Box<dyn Fn() + Send>>,
    pub range: Range,
    pub show_help: bool,
    pub update: Option<tracti_model::Release>,
    pub show_update: bool,
    pub(crate) can_install: bool,
    pub(crate) install_update: bool,
    dismissed_update: Option<tracti_model::Release>,
    pub quit: bool,
    /// A live update stream was attached (peer pulls, or `tracti serve` events).
    pub has_events: bool,
    /// The event stream is still connected.
    pub events_live: bool,
    generation: u64,
    pending: BTreeMap<Slot, u64>,
    /// A rescan request is in flight.
    pub scanning: bool,
    /// A refresh hook exists (local mode); a remote server is never rescanned.
    pub can_rescan: bool,
    /// Last time header data arrived.
    pub last_update: Option<Instant>,
    pub message: Option<Message>,
    pub header: Option<HeaderData>,
    pub overview: Option<OverviewData>,
    /// The overview chart's bucket under the mouse or picked with ←/→.
    pub chart_cursor: Option<usize>,
    /// Where the overview chart was last drawn, and its bucket count.
    pub chart: crate::ui::widgets::ColumnLayout,
    pub chart_len: usize,
    pub tree: TreeView,
    pub sessions: SessionsView,
    pub projects: ProjectsView,
    pub models: ModelsView,
    pub machines: Option<MachinesData>,
    /// Each machine's resources (Compute Usage), reloaded on a timer.
    pub compute: Option<ComputeData>,
    /// When `compute` last arrived.
    compute_at: Option<Instant>,
    pub explore: ExploreView,
    /// Plan meters (forecasts) and misc estimates, for the overview.
    pub plan: Option<PlanData>,
    /// Allocation states, for the header, overview and tree.
    pub alerts: Option<AlertsData>,
    pub efficiency: EfficiencyView,
    /// Allocation edits in flight (generations).
    edits: BTreeSet<u64>,
    initial_scan_sent: bool,
    tz_offset_secs: i32,
}

pub fn install_instructions(release: &tracti_model::Release) -> String {
    if release.github_tag() == "development" {
        return format!("tracti-{0}-<target>.tar.gz and SHA256SUMS-{0}", release.tag);
    }
    format!(
        "cargo install --locked --git {} --tag {} tracti",
        env!("CARGO_PKG_REPOSITORY"),
        release.tag
    )
}

impl App {
    pub fn new(has_events: bool) -> App {
        App {
            tab: Tab::Overview,
            fresh: Freshness::default(),
            sync_now: None,
            range: Range::Week,
            show_help: false,
            update: None,
            show_update: false,
            can_install: false,
            install_update: false,
            dismissed_update: None,
            quit: false,
            has_events,
            events_live: has_events,
            generation: 0,
            pending: BTreeMap::new(),
            scanning: false,
            can_rescan: true,
            last_update: None,
            message: None,
            header: None,
            overview: None,
            chart_cursor: None,
            chart: Default::default(),
            chart_len: 0,
            tree: TreeView::default(),
            sessions: SessionsView::default(),
            projects: ProjectsView::default(),
            models: ModelsView::default(),
            machines: None,
            compute: None,
            compute_at: None,
            explore: ExploreView::default(),
            plan: None,
            alerts: None,
            efficiency: EfficiencyView::default(),
            edits: BTreeSet::new(),
            initial_scan_sent: false,
            tz_offset_secs: chrono::Local::now().offset().local_minus_utc(),
        }
    }

    /// True while any edit or sync is in flight (view loads don't count:
    /// preloads run in the background).
    pub fn busy(&self) -> bool {
        self.scanning || !self.edits.is_empty()
    }

    pub fn is_pending(&self, slot: Slot) -> bool {
        self.pending.contains_key(&slot)
    }

    pub fn tz_offset_secs(&self) -> i32 {
        self.tz_offset_secs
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

    fn job(&mut self, job: Job) -> (u64, Job) {
        self.generation += 1;
        self.pending.insert(job.slot(), self.generation);
        (self.generation, job)
    }

    fn from(&self) -> Option<DateTime<Utc>> {
        self.range.from(Utc::now())
    }

    /// A job for `slot` answering `key`, unless one is already loaded (or
    /// loading) since the last sync. `promote` re-sends a job still queued
    /// in the background, so a tab being looked at never waits behind
    /// preloads.
    fn want(&mut self, out: &mut Vec<(u64, Job)>, key: String, job: Job, promote: bool) {
        let slot = job.slot();
        if self.fresh.is_fresh(slot, &key) && !(promote && self.is_pending(slot)) {
            return;
        }
        self.fresh.mark(slot, key);
        out.push(self.job(job));
    }

    /// The jobs `tab` still needs: those not loaded for the current
    /// question (range, grouping, filters) since the last sync.
    fn tab_jobs(&mut self, tab: Tab, promote: bool) -> Vec<(u64, Job)> {
        let from = self.from();
        let range = self.range.label();
        let tz_offset_secs = self.tz_offset_secs;
        let mut out = Vec::new();
        match tab {
            Tab::Overview => {
                let bucket = if self.range == Range::Day {
                    Bucket::Hour
                } else {
                    Bucket::Day
                };
                let job = Job::Overview {
                    from,
                    tz_offset_secs,
                    bucket,
                };
                self.want(&mut out, range.into(), job, promote);
                self.want(&mut out, range.into(), Job::Plan { from }, promote);
            }
            Tab::Sessions if !self.sessions.flat => {
                self.want(&mut out, range.into(), Job::Tree { from }, promote);
            }
            Tab::Sessions => {
                let live = self.sessions.live;
                let job = Job::Sessions {
                    from,
                    live,
                    filter: Vec::new(),
                };
                self.want(&mut out, format!("{range}|{live}"), job, promote);
                if let Some(d) = &self.sessions.detail {
                    let key = format!("{}:{}", d.provider, d.id);
                    let job = Job::SessionDetail {
                        provider: d.provider,
                        id: d.id.clone(),
                    };
                    self.want(&mut out, key, job, promote);
                }
            }
            Tab::Projects => self.want(&mut out, range.into(), Job::Projects { from }, promote),
            Tab::Models => self.want(&mut out, range.into(), Job::Models { from }, promote),
            Tab::Machines => {
                self.want(&mut out, range.into(), Job::Machines { from }, promote);
            }
            Tab::Compute => {
                let job = Job::Compute {
                    history_secs: tracti_view::compute::HISTORY_SECS,
                };
                self.want(&mut out, String::new(), job, promote);
            }
            Tab::Explore => {
                // Keyed on the query minus the clock.
                let key = format!("{range}|{:?}", self.explore.query(None, tz_offset_secs));
                let query = self.explore.query(from, tz_offset_secs);
                self.want(&mut out, key, Job::Explore { query }, promote);
            }
            Tab::Efficiency => {
                let key = format!("{range}|{:?}", self.efficiency.query(None));
                let query = self.efficiency.query(from);
                self.want(&mut out, key, Job::Efficiency { query }, promote);
            }
        }
        out
    }

    /// Whatever is stale: the header, the current tab and allocation
    /// states in the foreground, then (with `preload`) every other tab in
    /// one background request, so switching to it is instant.
    fn load(&mut self, preload: bool) -> Vec<Request> {
        let from = self.from();
        let range = self.range.label().to_string();
        let mut jobs = Vec::new();
        self.want(&mut jobs, range, Job::Header { from }, false);
        jobs.extend(self.tab_jobs(self.tab, true));
        let tz_offset_secs = self.tz_offset_secs;
        self.want(
            &mut jobs,
            String::new(),
            Job::Alerts { tz_offset_secs },
            false,
        );
        let mut bg = Vec::new();
        for t in Tab::ALL {
            if preload && t != self.tab {
                bg.extend(self.tab_jobs(t, false));
            }
        }
        let mut out = vec![Request::jobs(jobs)];
        if !bg.is_empty() {
            out.push(Request {
                background: true,
                ..Request::jobs(bg)
            });
        }
        out
    }

    /// New data may have landed (a scan, a peer pull, a server event):
    /// every tab is stale; reload the current one and preload the rest.
    pub fn data_changed(&mut self) -> Vec<Request> {
        self.fresh.bump();
        self.load(true)
    }

    /// Reload Compute Usage every [`tracti_view::compute::RELOAD_EVERY`]
    /// while it is shown (resource samples send no update events).
    pub fn compute_tick(&mut self) -> Vec<Request> {
        if self.tab != Tab::Compute || self.is_pending(Slot::Compute) {
            return Vec::new();
        }
        // Timed from the last answer or attempt, so a failing server is
        // asked again only every period too.
        let Some(at) = self.compute_at else {
            self.compute_at = Some(Instant::now());
            return Vec::new();
        };
        if at.elapsed() < tracti_view::compute::RELOAD_EVERY {
            return Vec::new();
        }
        self.compute_at = Some(Instant::now());
        self.fresh.forget(Slot::Compute);
        self.reload_current()
    }

    /// The timer, or `R`: rescan local logs (the reload follows when the
    /// scan lands); without a refresh hook (remote), reload at once.
    pub fn refresh(&mut self, rescan: bool) -> Vec<Request> {
        if rescan && self.can_rescan {
            self.scanning = true;
            return vec![Request {
                rescan: true,
                ..Default::default()
            }];
        }
        self.data_changed()
    }

    /// First requests: the current tab from stored data at once; a rescan
    /// follows when the header lands, and every tab is preloaded after it.
    pub fn startup(&mut self) -> Vec<Request> {
        self.load(false)
    }

    /// The current tab after its question changed (grouping, filters,
    /// view): only what is stale.
    fn reload_current(&mut self) -> Vec<Request> {
        vec![Request::jobs(self.tab_jobs(self.tab, true))]
    }

    /// Show `tab`: what was preloaded shows at once; only what is stale
    /// (or still queued behind preloads) is asked for.
    pub fn switch_tab(&mut self, tab: Tab) -> Vec<Request> {
        self.tab = tab;
        let jobs = self.tab_jobs(tab, true);
        if jobs.is_empty() {
            Vec::new()
        } else {
            vec![Request::jobs(jobs)]
        }
    }

    /// Apply a worker reply. Stale replies (superseded jobs) are dropped.
    pub fn apply(&mut self, reply: Reply) -> Vec<Request> {
        let mut out = Vec::new();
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
            // Nothing new: keep what is shown, unless it has aged.
            if !self.fresh.after_sync(rows, tracti_view::cache::MAX_AGE) {
                return out;
            }
            return self.load(true);
        }
        if reply.slot == Slot::Edit {
            return self.apply_edit(reply.generation, reply.result);
        }
        if self.pending.get(&reply.slot) != Some(&reply.generation) {
            return out;
        }
        self.pending.remove(&reply.slot);
        let payload = match reply.result {
            Ok(p) => p,
            Err(e) => {
                // Ask again next time.
                self.fresh.forget(reply.slot);
                if reply.slot == Slot::Efficiency {
                    // Shown in the view (e.g. a server too old for it).
                    self.efficiency.error = Some(e);
                    self.efficiency.data = None;
                } else {
                    self.error(e);
                }
                return out;
            }
        };
        match payload {
            Payload::Header(h) => {
                self.header = Some(*h);
                self.last_update = Some(Instant::now());
                if !self.initial_scan_sent {
                    self.initial_scan_sent = true;
                    // Rescan (everything reloads after it), or with nothing
                    // to rescan, preload the other tabs now.
                    out = if self.can_rescan {
                        self.refresh(true)
                    } else {
                        self.load(true)
                    };
                }
            }
            Payload::Overview(o) => self.overview = Some(*o),
            Payload::Tree(t) => self.tree.set_root(*t),
            Payload::Sessions(list) => {
                // Keep the selection on the same session.
                let keep = self
                    .sessions
                    .selected()
                    .map(|s| (s.provider, s.session_id.clone()));
                let idx = keep.and_then(|(p, id)| {
                    list.iter()
                        .position(|s| s.provider == p && s.session_id == id)
                });
                let len = list.len();
                self.sessions.list = Some(list);
                if let Some(i) = idx {
                    self.sessions.state.select(Some(i));
                }
                clamp_sel(&mut self.sessions.state, len);
            }
            Payload::SessionDetail(d) => {
                if let Some(v) = &mut self.sessions.detail
                    && v.provider == d.session.provider
                    && v.id == d.session.session_id
                {
                    v.data = Some(*d);
                }
            }
            Payload::Projects(p) => {
                let len = p.projects.len();
                self.projects.data = Some(*p);
                clamp_sel(&mut self.projects.state, len);
            }
            Payload::Models(m) => {
                // Keep the selection on the same line.
                let keep = self.models.state.selected().and_then(|i| {
                    let l = *self.models.lines().get(i)?;
                    let d = self.models.data.as_ref()?;
                    let m = d.models.get(l.model)?;
                    Some((m.model.clone(), l.via.map(|j| m.via[j].0)))
                });
                self.models.data = Some(*m);
                let lines = self.models.lines();
                if let (Some((model, via)), Some(d)) = (keep, &self.models.data) {
                    let at = lines.iter().position(|l| {
                        let m = &d.models[l.model];
                        m.model == model && l.via.map(|j| m.via[j].0) == via
                    });
                    if at.is_some() {
                        self.models.state.select(at);
                    }
                }
                clamp_sel(&mut self.models.state, lines.len());
            }
            Payload::Machines(m) => self.machines = Some(*m),
            Payload::Compute(c) => {
                self.compute = Some(*c);
                self.compute_at = Some(Instant::now());
            }
            Payload::Explore(e) => {
                let len = e.table.rows.len();
                self.explore.data = Some(*e);
                clamp_sel(&mut self.explore.state, len);
            }
            Payload::ExploreValues(e) => {
                if let Some(p) = self.explore.picker.as_mut() {
                    p.data = Some(*e);
                }
            }
            Payload::Plan(p) => self.plan = Some(*p),
            Payload::Alerts(a) => {
                let allocated: HashSet<NodeId> =
                    a.allocations.iter().map(|x| x.node.clone()).collect();
                if allocated != self.tree.allocated {
                    self.tree.allocated = allocated;
                    self.tree.rebuild();
                }
                self.alerts = Some(*a);
            }
            Payload::Efficiency(e) => {
                let len = e.table.rows.len();
                self.efficiency.data = Some(*e);
                self.efficiency.error = None;
                clamp_sel(&mut self.efficiency.state, len);
            }
            // Edit replies are handled above.
            // Peers are edited in the config file or the desktop app.
            Payload::AllocationSaved(_)
            | Payload::AllocationDeleted(_)
            | Payload::Scanned(_)
            | Payload::Peers(_)
            | Payload::PeerProbe(_)
            | Payload::PeerAdded(_)
            | Payload::PeerRemoved(_) => {}
        }
        out
    }

    /// An allocation edit landed: confirm it and reload allocation states
    /// (header, overview and tree markers), or show why it failed. A failed
    /// save keeps its form open to be corrected.
    fn apply_edit(&mut self, generation: u64, result: Result<Payload, String>) -> Vec<Request> {
        self.edits.remove(&generation);
        let ours =
            matches!(&self.tree.edit, Some(TreeEdit::Form(f)) if f.saving == Some(generation));
        match result {
            Ok(Payload::AllocationSaved(a)) => {
                if ours {
                    self.tree.edit = None;
                }
                self.info(format!(
                    "{} limit {} set on {}",
                    a.window,
                    a.limit,
                    self.filter_label(&a.node)
                ));
            }
            Ok(Payload::AllocationDeleted(k)) => self.info(format!(
                "{} limit removed from {}",
                k.window,
                self.filter_label(&k.node)
            )),
            Ok(_) => {}
            Err(e) => {
                if ours && let Some(TreeEdit::Form(f)) = &mut self.tree.edit {
                    f.saving = None;
                }
                self.error(e);
                return Vec::new();
            }
        }
        let tz_offset_secs = self.tz_offset_secs;
        let job = self.job(Job::Alerts { tz_offset_secs });
        vec![Request {
            background: false,
            rescan: false,
            jobs: vec![job],
        }]
    }

    fn edit_request(&mut self, job: Job) -> (u64, Vec<Request>) {
        self.generation += 1;
        let generation = self.generation;
        self.edits.insert(generation);
        let req = Request {
            background: false,
            rescan: false,
            jobs: vec![(generation, job)],
        };
        (generation, vec![req])
    }

    /// The node's own allocations, in window order.
    pub fn allocations_of(&self, id: &NodeId) -> Vec<&Allocation> {
        let mut v: Vec<&Allocation> = self
            .alerts
            .as_ref()
            .map(|a| a.allocations.iter().filter(|a| a.node == *id).collect())
            .unwrap_or_default();
        v.sort_by_key(|a| a.window);
        v
    }

    pub fn alloc_problem(&self) -> Option<&'static str> {
        let (node, window, original) = self.tree.edit.as_ref()?.target();
        tracti_view::worker::allocation_problem(
            self.tree.selected_node(),
            self.alerts.as_ref(),
            node,
            window,
            original,
        )
    }

    /// The selected tree node's id, for an allocation edit.
    fn editable_node(&self) -> Result<NodeId, String> {
        let node = self.tree.selected_node().ok_or("nothing selected")?;
        node.id
            .clone()
            .ok_or_else(|| "this node can't have allocations".into())
    }

    /// `a`: the form, on an existing allocation's window (else weekly),
    /// prefilled with that window's limit.
    fn open_alloc_form(&mut self) {
        let node = match self.editable_node() {
            Ok(n) => n,
            Err(e) => return self.error(e),
        };
        let original = self.allocations_of(&node).into_iter().next().cloned();
        let window = original.as_ref().map_or(AllocWindow::Weekly, |a| a.window);
        let input = original
            .as_ref()
            .map(|a| a.limit.to_string())
            .unwrap_or_default();
        self.tree.edit = Some(TreeEdit::Form(AllocForm {
            node,
            window,
            original,
            input,
            edited: false,
            saving: None,
        }));
    }

    /// `x`: confirm (or pick) which of the node's allocations to remove.
    fn open_alloc_delete(&mut self) {
        let node = match self.editable_node() {
            Ok(n) => n,
            Err(e) => return self.error(e),
        };
        let choices: Vec<_> = self.allocations_of(&node).into_iter().cloned().collect();
        if choices.is_empty() {
            let label = self.filter_label(&node);
            return self.error(format!("{label} has no allocation to delete"));
        }
        self.tree.edit = Some(TreeEdit::Delete(AllocDelete {
            node,
            choices,
            index: 0,
        }));
    }

    fn on_edit_key(&mut self, key: KeyEvent) -> Vec<Request> {
        let deleting = matches!(self.tree.edit, Some(TreeEdit::Delete(_)));
        if self.alloc_problem().is_some() {
            if key.code == KeyCode::Esc
                || (deleting && matches!(key.code, KeyCode::Char('n' | 'q')))
            {
                self.tree.edit = None;
            }
            return Vec::new();
        }
        if (key.code == KeyCode::Enter || (deleting && key.code == KeyCode::Char('y')))
            && (self.is_pending(Slot::Alerts)
                || self.is_pending(Slot::Tree)
                || !self.fresh.is_fresh(Slot::Alerts, "")
                || !self.fresh.is_fresh(Slot::Tree, self.range.label()))
        {
            self.error("Refresh the limits and try again.");
            return Vec::new();
        }
        match self.tree.edit.take() {
            Some(TreeEdit::Form(f)) => self.on_form_key(f, key),
            Some(TreeEdit::Delete(d)) => self.on_delete_key(d, key),
            None => Vec::new(),
        }
    }

    fn on_form_key(&mut self, mut f: AllocForm, key: KeyEvent) -> Vec<Request> {
        let shift = |f: &mut AllocForm, app: &App, by: isize| {
            f.window = cycle_window(f.window, by);
            f.original = app
                .alerts
                .as_ref()
                .and_then(|a| a.allocation(&f.node, f.window))
                .cloned();
            if !f.edited {
                f.input = f
                    .original
                    .as_ref()
                    .map(|a| a.limit.to_string())
                    .unwrap_or_default();
            }
        };
        match key.code {
            KeyCode::Esc => return Vec::new(),
            KeyCode::Tab | KeyCode::Right => shift(&mut f, self, 1),
            KeyCode::BackTab | KeyCode::Left => shift(&mut f, self, -1),
            KeyCode::Backspace => {
                f.input.pop();
                f.edited = true;
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                f.input.push(c);
                f.edited = true;
            }
            KeyCode::Enter if f.saving.is_none() => {
                let limit = f.input.parse::<Limit>().and_then(|l| match l {
                    Limit::Percent(_) if !is_plan_window(f.window) => Err(format!(
                        "a percent limit is a share of a plan window: use five_hour or weekly, or $ for a {} limit",
                        f.window
                    )),
                    l => Ok(l),
                });
                match limit {
                    Ok(limit) => {
                        let job = Job::PutAllocation(AllocationInput {
                            node: f.node.clone(),
                            window: f.window,
                            limit,
                            note: None,
                        });
                        let (generation, reqs) = self.edit_request(job);
                        f.saving = Some(generation);
                        self.tree.edit = Some(TreeEdit::Form(f));
                        return reqs;
                    }
                    Err(e) => self.error(e),
                }
            }
            _ => {}
        }
        self.tree.edit = Some(TreeEdit::Form(f));
        Vec::new()
    }

    fn on_delete_key(&mut self, mut d: AllocDelete, key: KeyEvent) -> Vec<Request> {
        let n = d.choices.len();
        match key.code {
            KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('q') => return Vec::new(),
            KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => d.index = (d.index + 1) % n,
            KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => {
                d.index = (d.index + n - 1) % n
            }
            KeyCode::Enter | KeyCode::Char('y') => {
                let window = d.choices[d.index].window;
                let job = Job::DeleteAllocation(AllocationKey {
                    node: d.node,
                    window,
                });
                return self.edit_request(job).1;
            }
            _ => {}
        }
        self.tree.edit = Some(TreeEdit::Delete(d));
        Vec::new()
    }

    pub(crate) fn set_update(&mut self, release: Option<tracti_model::Release>) {
        self.update = release.filter(|r| Some(r) != self.dismissed_update.as_ref());
        self.show_update &= self.update.is_some();
    }

    /// Handle one key press.
    pub fn on_key(&mut self, key: KeyEvent) -> Vec<Request> {
        if key.kind == KeyEventKind::Release {
            return Vec::new();
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(key.code, KeyCode::Char('c')) {
            self.show_update = false;
            self.quit = true;
            return Vec::new();
        }
        if self.show_update {
            match key.code {
                KeyCode::Char('q') => self.quit = true,
                #[cfg(unix)]
                KeyCode::Enter if self.can_install => {
                    self.install_update = true;
                    self.quit = true;
                }
                KeyCode::Char('d') => {
                    self.dismissed_update = self.update.take();
                    self.show_update = false;
                }
                KeyCode::Esc | KeyCode::Char('U') => self.show_update = false,
                _ => {}
            }
            return Vec::new();
        }
        if self.explore.picker.is_some() && self.tab == Tab::Explore {
            return self.on_picker_key(key);
        }
        if self.tree.edit.is_some() && self.in_tree() {
            return self.on_edit_key(key);
        }
        if self.show_help {
            match key.code {
                KeyCode::Char('q') => self.quit = true,
                _ => self.show_help = false,
            }
            return Vec::new();
        }
        match key.code {
            KeyCode::Char('q') => {
                self.quit = true;
                return Vec::new();
            }
            KeyCode::Char('U') if self.update.is_some() => {
                self.show_update = true;
                return Vec::new();
            }
            KeyCode::Char('?') => {
                self.show_help = true;
                return Vec::new();
            }
            KeyCode::Char(c @ '1'..='8') => {
                let tab = Tab::ALL[(c as usize) - ('1' as usize)];
                return self.switch_tab(tab);
            }
            KeyCode::Tab => return self.switch_tab(self.tab.offset(1)),
            KeyCode::BackTab => return self.switch_tab(self.tab.offset(-1)),
            KeyCode::Char('r') => {
                self.range = self.range.next();
                self.info(format!("range: {}", self.range.label()));
                // Another question: every key changes, no sync needed.
                return self.load(true);
            }
            KeyCode::Char('R') => {
                self.info("refreshing…");
                if let Some(sync) = &self.sync_now {
                    sync();
                }
                return self.refresh(true);
            }
            _ => {}
        }
        match self.tab {
            Tab::Overview => self.on_overview_key(key),
            Tab::Machines | Tab::Compute => Vec::new(),
            Tab::Sessions if key.code == KeyCode::Char('v') => self.toggle_sessions_view(),
            Tab::Sessions if self.sessions.flat => self.on_sessions_key(key),
            Tab::Sessions => self.on_tree_key(key),
            Tab::Projects => self.on_projects_key(key),
            Tab::Models => self.on_models_key(key),
            Tab::Explore => self.on_explore_key(key),
            Tab::Efficiency => self.on_efficiency_key(key),
        }
    }

    /// Whether the Sessions tab shows the tree.
    pub fn in_tree(&self) -> bool {
        self.tab == Tab::Sessions && !self.sessions.flat
    }

    /// Sessions: tree ⇄ flat list.
    fn toggle_sessions_view(&mut self) -> Vec<Request> {
        let s = &mut self.sessions;
        s.flat = !s.flat;
        s.detail = None;
        s.state.select(Some(0));
        self.reload_current()
    }

    /// ←/→ walk the chart's buckets (from the latest); Esc lets go.
    fn on_overview_key(&mut self, key: KeyEvent) -> Vec<Request> {
        let n = self.chart_len;
        if n == 0 {
            return Vec::new();
        }
        let last = n - 1;
        self.chart_cursor = match key.code {
            KeyCode::Left | KeyCode::Char('h') => Some(
                self.chart_cursor
                    .map_or(last, |c| c.min(last).saturating_sub(1)),
            ),
            KeyCode::Right | KeyCode::Char('l') => {
                Some(self.chart_cursor.map_or(last, |c| (c + 1).min(last)))
            }
            KeyCode::Esc => None,
            _ => self.chart_cursor,
        };
        Vec::new()
    }

    /// Hover over the overview chart picks its bucket; leaving clears it.
    /// Whether anything changed.
    pub fn on_mouse(&mut self, m: MouseEvent) -> bool {
        if self.tab != Tab::Overview || self.show_help || self.show_update {
            return false;
        }
        if !matches!(m.kind, MouseEventKind::Moved | MouseEventKind::Drag(_)) {
            return false;
        }
        let at = self.chart.index_at(m.column, m.row);
        let changed = at != self.chart_cursor;
        self.chart_cursor = at;
        changed
    }

    fn on_efficiency_key(&mut self, key: KeyEvent) -> Vec<Request> {
        let len = self.efficiency.rows().len();
        let ef = &mut self.efficiency;
        let regroup = |ef: &mut EfficiencyView| {
            ef.state.select(Some(0));
            ef.data = None;
        };
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => move_sel(&mut ef.state, len, 1),
            KeyCode::Up | KeyCode::Char('k') => move_sel(&mut ef.state, len, -1),
            KeyCode::PageDown => move_sel(&mut ef.state, len, 10),
            KeyCode::PageUp => move_sel(&mut ef.state, len, -10),
            KeyCode::Home | KeyCode::Char('g') => move_sel(&mut ef.state, len, -(len as isize)),
            KeyCode::End | KeyCode::Char('G') => move_sel(&mut ef.state, len, len as isize),
            KeyCode::Right | KeyCode::Char('l') => {
                ef.cycle(1);
                regroup(ef);
                return self.reload_current();
            }
            KeyCode::Left | KeyCode::Char('h') => {
                ef.cycle(-1);
                regroup(ef);
                return self.reload_current();
            }
            KeyCode::Char(c) if EFFICIENCY_DIMS.iter().any(|(_, k)| *k == c) => {
                if let Some((d, _)) = EFFICIENCY_DIMS.iter().find(|(_, k)| *k == c)
                    && ef.group != *d
                {
                    ef.group = *d;
                    regroup(ef);
                    return self.reload_current();
                }
            }
            KeyCode::Enter => {
                // Explore the row's usage, one level down.
                let Some(row) = ef.selected() else {
                    return Vec::new();
                };
                let d = ef.group;
                match node_for(&row.key, d) {
                    Some(id) => {
                        self.explore.filters = vec![id];
                        self.explore.group_by = vec![next_dim(d)];
                        self.explore.state.select(Some(0));
                        return self.switch_tab(Tab::Explore);
                    }
                    None => self.error("this row can't be explored (branches have no node id)"),
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn on_tree_key(&mut self, key: KeyEvent) -> Vec<Request> {
        let t = &mut self.tree;
        let len = t.rows.len();
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => move_sel(&mut t.state, len, 1),
            KeyCode::Up | KeyCode::Char('k') => move_sel(&mut t.state, len, -1),
            KeyCode::PageDown => move_sel(&mut t.state, len, 10),
            KeyCode::PageUp => move_sel(&mut t.state, len, -10),
            KeyCode::Home | KeyCode::Char('g') => move_sel(&mut t.state, len, -(len as isize)),
            KeyCode::End | KeyCode::Char('G') => move_sel(&mut t.state, len, len as isize),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => t.expand(),
            KeyCode::Left | KeyCode::Char('h') => t.collapse(),
            KeyCode::Char('e') => t.set_all(true),
            KeyCode::Char('c') => t.set_all(false),
            KeyCode::Char('a') => self.open_alloc_form(),
            KeyCode::Char('x') => self.open_alloc_delete(),
            KeyCode::Char('f') => match t.filters_for_selected() {
                Ok((filters, kind)) => {
                    self.explore.filters = filters;
                    self.explore.group_by = explore_group_for(kind);
                    self.explore.state.select(Some(0));
                    return self.switch_tab(Tab::Explore);
                }
                Err(e) => self.error(e),
            },
            _ => {}
        }
        Vec::new()
    }

    fn open_detail(&mut self) -> Vec<Request> {
        let Some(s) = self.sessions.selected() else {
            return Vec::new();
        };
        let (provider, id) = (s.provider, s.session_id.clone());
        if self
            .sessions
            .detail
            .as_ref()
            .is_some_and(|d| d.provider == provider && d.id == id)
        {
            return Vec::new();
        }
        self.sessions.detail = Some(DetailView {
            provider,
            id: id.clone(),
            data: None,
        });
        self.fresh
            .mark(Slot::SessionDetail, format!("{provider}:{id}"));
        let job = self.job(Job::SessionDetail { provider, id });
        vec![Request {
            background: false,
            rescan: false,
            jobs: vec![job],
        }]
    }

    fn on_sessions_key(&mut self, key: KeyEvent) -> Vec<Request> {
        let len = self.sessions.list.as_ref().map_or(0, Vec::len);
        let st = &mut self.sessions.state;
        let moved = match key.code {
            KeyCode::Down | KeyCode::Char('j') => {
                move_sel(st, len, 1);
                true
            }
            KeyCode::Up | KeyCode::Char('k') => {
                move_sel(st, len, -1);
                true
            }
            KeyCode::PageDown => {
                move_sel(st, len, 10);
                true
            }
            KeyCode::PageUp => {
                move_sel(st, len, -10);
                true
            }
            KeyCode::Home | KeyCode::Char('g') => {
                move_sel(st, len, -(len as isize));
                true
            }
            KeyCode::End | KeyCode::Char('G') => {
                move_sel(st, len, len as isize);
                true
            }
            KeyCode::Enter => return self.open_detail(),
            KeyCode::Esc => {
                self.sessions.detail = None;
                false
            }
            KeyCode::Char('l') => {
                self.sessions.live = !self.sessions.live;
                self.sessions.state.select(Some(0));
                self.info(if self.sessions.live {
                    "showing live sessions (active in the last 10 minutes)"
                } else {
                    "showing all sessions in range"
                });
                return self.reload_current();
            }
            _ => false,
        };
        // The detail pane follows the selection.
        if moved && self.sessions.detail.is_some() {
            return self.open_detail();
        }
        Vec::new()
    }

    fn on_projects_key(&mut self, key: KeyEvent) -> Vec<Request> {
        let len = self.projects.data.as_ref().map_or(0, |d| d.projects.len());
        let st = &mut self.projects.state;
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => move_sel(st, len, 1),
            KeyCode::Up | KeyCode::Char('k') => move_sel(st, len, -1),
            KeyCode::PageDown => move_sel(st, len, 10),
            KeyCode::PageUp => move_sel(st, len, -10),
            KeyCode::Enter => {
                let id = self
                    .projects
                    .data
                    .as_ref()
                    .zip(self.projects.state.selected())
                    .and_then(|(d, i)| d.projects.get(i))
                    .map(|p| p.project.id.clone());
                if let Some(id) = id {
                    self.explore.filters = vec![NodeId::Project(id)];
                    self.explore.group_by = vec![Dim::Session];
                    self.explore.state.select(Some(0));
                    return self.switch_tab(Tab::Explore);
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn on_models_key(&mut self, key: KeyEvent) -> Vec<Request> {
        let len = self.models.lines().len();
        let st = &mut self.models.state;
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => move_sel(st, len, 1),
            KeyCode::Up | KeyCode::Char('k') => move_sel(st, len, -1),
            KeyCode::PageDown => move_sel(st, len, 10),
            KeyCode::PageUp => move_sel(st, len, -10),
            KeyCode::Home | KeyCode::Char('g') => move_sel(st, len, -(len as isize)),
            KeyCode::End | KeyCode::Char('G') => move_sel(st, len, len as isize),
            KeyCode::Enter => {
                if let Some(filters) = self.models.filters_for_selected() {
                    self.explore.filters = filters;
                    self.explore.group_by = vec![Dim::Project];
                    self.explore.state.select(Some(0));
                    return self.switch_tab(Tab::Explore);
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn on_explore_key(&mut self, key: KeyEvent) -> Vec<Request> {
        let len = self.explore.rows().len();
        let ex = &mut self.explore;
        let n_dims = EXPLORE_DIMS.len();
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => move_sel(&mut ex.state, len, 1),
            KeyCode::Up | KeyCode::Char('k') => move_sel(&mut ex.state, len, -1),
            KeyCode::PageDown => move_sel(&mut ex.state, len, 10),
            KeyCode::PageUp => move_sel(&mut ex.state, len, -10),
            KeyCode::Left | KeyCode::Char('h') => ex.cursor = (ex.cursor + n_dims - 1) % n_dims,
            KeyCode::Right | KeyCode::Char('l') => ex.cursor = (ex.cursor + 1) % n_dims,
            KeyCode::Char(' ') => {
                let d = ex.cursor_dim();
                ex.toggle(d);
                ex.state.select(Some(0));
                return self.reload_current();
            }
            // Letter accelerators (in the help): toggle and move there.
            KeyCode::Char(c) if EXPLORE_DIMS.iter().any(|(_, k)| *k == c) => {
                if let Some(i) = EXPLORE_DIMS.iter().position(|(_, k)| *k == c) {
                    ex.cursor = i;
                    ex.toggle(EXPLORE_DIMS[i].0);
                    ex.state.select(Some(0));
                    return self.reload_current();
                }
            }
            KeyCode::Char('t') => {
                ex.cycle_bucket();
                ex.state.select(Some(0));
                return self.reload_current();
            }
            // Up one level: drop the last filter.
            KeyCode::Char('x') | KeyCode::Backspace => {
                if ex.filters.pop().is_some() {
                    ex.state.select(Some(0));
                    return self.reload_current();
                }
            }
            KeyCode::Char('X') => {
                if !ex.filters.is_empty() {
                    ex.filters.clear();
                    ex.state.select(Some(0));
                    return self.reload_current();
                }
            }
            KeyCode::Char('/') => {
                let d = ex.cursor_dim();
                ex.picker = Some(ValuePicker::new(d));
                let from = self.from();
                let query = self.explore.values_query(d, from);
                let job = self.job(Job::ExploreValues { query });
                return vec![Request {
                    background: false,
                    rescan: false,
                    jobs: vec![job],
                }];
            }
            KeyCode::Enter => match ex.drill() {
                Ok(()) => return self.reload_current(),
                Err(e) => self.error(e),
            },
            _ => {}
        }
        Vec::new()
    }

    /// The picker's rows matching what was typed: (row index, label),
    /// matched on the label or the raw value, case-insensitively.
    pub fn picker_matches(&self) -> Vec<(usize, String)> {
        let Some(p) = &self.explore.picker else {
            return Vec::new();
        };
        let Some(data) = &p.data else {
            return Vec::new();
        };
        let needle = p.text.to_lowercase();
        data.table
            .rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| {
                let v = r.key.get(&p.dim).map_or("", String::as_str);
                let label = match p.dim {
                    // Titles from the picker's own data.
                    Dim::Session => data
                        .session_titles
                        .get(v)
                        .map(|t| fmt::one_line(t))
                        .unwrap_or_else(|| fmt::short_id(v)),
                    d => self.dim_value(d, v),
                };
                let hit = needle.is_empty()
                    || label.to_lowercase().contains(&needle)
                    || v.to_lowercase().contains(&needle);
                hit.then_some((i, label))
            })
            .collect()
    }

    fn on_picker_key(&mut self, key: KeyEvent) -> Vec<Request> {
        let n = self.picker_matches().len();
        let Some(p) = self.explore.picker.as_mut() else {
            return Vec::new();
        };
        match key.code {
            KeyCode::Esc => self.explore.picker = None,
            KeyCode::Backspace => {
                p.text.pop();
                p.sel = 0;
            }
            KeyCode::Down => p.sel = (p.sel + 1).min(n.saturating_sub(1)),
            KeyCode::Up => p.sel = p.sel.saturating_sub(1),
            KeyCode::Char(c) => {
                p.text.push(c);
                p.sel = 0;
            }
            KeyCode::Enter => {
                let matches = self.picker_matches();
                let Some(p) = self.explore.picker.take() else {
                    return Vec::new();
                };
                let row = matches
                    .get(p.sel)
                    .and_then(|(i, _)| p.data.as_ref()?.table.rows.get(*i));
                let id = match row {
                    Some(r) => match node_for(&r.key, p.dim) {
                        Some(id) => id,
                        None => {
                            self.error("this value can't be a filter (no node id)");
                            return Vec::new();
                        }
                    },
                    // Nothing matched: the text as a node id
                    // (`provider:codex`, `tag:team`).
                    None => match p.text.trim().parse::<NodeId>() {
                        Ok(id) => id,
                        Err(_) if p.text.trim().is_empty() => return Vec::new(),
                        Err(e) => {
                            self.error(e.to_string());
                            return Vec::new();
                        }
                    },
                };
                let regroup = row.is_some().then_some(p.dim);
                let ex = &mut self.explore;
                ex.add_filter(id);
                if let Some(d) = regroup {
                    ex.regroup_after_filter(d);
                }
                ex.state.select(Some(0));
                return self.reload_current();
            }
            _ => {}
        }
        Vec::new()
    }

    // ---- display names ----

    pub fn project_name(&self, id: &str) -> String {
        if id == "unassigned" {
            return "no project".into();
        }
        self.header
            .as_ref()
            .and_then(|h| h.project_names.get(id).cloned())
            .unwrap_or_else(|| id.to_string())
    }

    pub fn account_name(&self, id: &str) -> String {
        let Some(id) = tracti_model::ids::account_id(id).filter(|s| !s.is_empty()) else {
            return "(no account)".into();
        };
        let accounts: &[Account] = self.header.as_ref().map_or(&[], |h| &h.accounts);
        match accounts.iter().find(|a| a.account_id == id) {
            Some(a) => account_label(a),
            None => fmt::short_id(id),
        }
    }

    /// Display text for a usage key value.
    pub fn dim_value(&self, d: Dim, v: &str) -> String {
        match d {
            Dim::Project => self.project_name(v),
            Dim::Account => self.account_name(v),
            Dim::Session => {
                let title = match self.tab {
                    Tab::Efficiency => self.efficiency.data.as_ref().map(|e| &e.session_titles),
                    _ => self.explore.data.as_ref().map(|e| &e.session_titles),
                }
                .and_then(|t| t.get(v));
                match title {
                    Some(t) => fmt::one_line(t),
                    None => fmt::short_id(v),
                }
            }
            Dim::Branch if v.is_empty() => "–".into(),
            Dim::Tag if v.is_empty() => "(untagged)".into(),
            Dim::Pane if v.is_empty() => "(no pane)".into(),
            Dim::Pane => self.pane_label(v),
            _ => v.to_string(),
        }
    }

    /// A pane's Rex label, from whichever loaded view knows it.
    pub fn pane_label(&self, block: &str) -> String {
        let from_explore = self
            .explore
            .data
            .as_ref()
            .and_then(|d| d.table.label(Dim::Pane, block));
        match from_explore {
            Some(l) => l.to_string(),
            None => fmt::short_id(block),
        }
    }

    /// Display text for a filter chip.
    pub fn filter_label(&self, id: &NodeId) -> String {
        match id {
            NodeId::Project(p) => format!("project:{}", self.project_name(p)),
            // Account labels already name the provider.
            NodeId::Account { account_id, .. } => self.account_name(account_id),
            NodeId::Session {
                provider,
                session_id,
            } => format!("sess:{provider}:{}", fmt::short_id(session_id)),
            NodeId::Pane(b) => format!("pane:{}", self.pane_label(b)),
            other => other.to_string(),
        }
    }
}
