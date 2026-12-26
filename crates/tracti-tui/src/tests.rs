//! Tests: a fake [`TractiApi`] with fixed synthetic data, render tests on a
//! `TestBackend`, and state tests for key handling.

use crate::app::{App, Range, Tab, TreeEdit};
use crate::worker::{self, Job, Payload, Reply, Request, Slot};
use crate::{RefreshHook, ui};
use chrono::{DateTime, Duration, Utc};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use tracti_model::api::{ApiResult, RangeQuery};
use tracti_model::{
    Account, AllocState, AllocWindow, Allocation, AllocationInput, AllocationKey, AllocationStatus,
    ApiError, Bucket, CheckQuery, CheckResult, Confidence, Cost, DataSource, Dim, EfficiencyQuery,
    EfficiencyRow, EfficiencyTable, ForecastBasis, ForecastQuery, Limit, Machine, MeterWindow,
    MiscEstimate, MiscQuery, ModelShare, NodeId, Project, ProjectSummary, Provider, Session,
    SessionKind, SessionQuery, Status, SurfaceShare, TokenCounts, TractiApi, TreeNode,
    TreeNodeKind, TreeQuery, UnresolvedDir, UsageQuery, UsageRow, UsageTable, WindowBasis,
    WindowForecast, WindowKind,
};

// ------------------------------------------------------------ fake API

struct Ev {
    provider: Provider,
    account: &'static str,
    machine: &'static str,
    project: &'static str,
    session: &'static str,
    model: &'static str,
    branch: &'static str,
    /// The Rex pane and tags of the session's launch (`""`/none: no launch).
    pane: &'static str,
    tag: &'static str,
    ts: DateTime<Utc>,
    cost: f64,
    estimated: bool,
}

/// Session → (pane, tag): s-alpha-1 ran in pane `cc:refactor` tagged
/// `team/lane-1`, s-beta-1 in an unlabelled pane, untagged.
fn launch_of(session: &str) -> (&'static str, &'static str) {
    match session {
        "s-alpha-1" => ("block:a1", "team/lane-1"),
        "s-beta-1" => ("block:b2", ""),
        _ => ("", ""),
    }
}

struct Fake {
    now: DateTime<Utc>,
    events: Vec<Ev>,
    /// Serve the phase-3 endpoints (forecast, misc, efficiency,
    /// allocations); off, they fail like an older `tracti serve`.
    phase3: bool,
    /// Stored allocations: alpha over its weekly limit, beta close to its
    /// daily one, the Claude account fine.
    allocs: Mutex<Vec<Allocation>>,
    /// Every put and delete received, in order.
    puts: Mutex<Vec<AllocationInput>>,
    deletes: Mutex<Vec<AllocationKey>>,
    /// Refuse puts with this message (as the engine's validation would).
    put_error: Mutex<Option<String>>,
}

const ALPHA: &str = "github.com/me/alpha";
const BETA: &str = "github.com/me/beta";

impl Fake {
    fn new() -> Fake {
        let now = Utc::now();
        let ev = |provider,
                  account,
                  machine,
                  project,
                  session,
                  model,
                  ago: Duration,
                  cost,
                  estimated| Ev {
            provider,
            account,
            machine,
            project,
            session,
            model,
            branch: "main",
            pane: launch_of(session).0,
            tag: launch_of(session).1,
            ts: now - ago,
            cost,
            estimated,
        };
        let fake = Fake {
            now,
            allocs: Mutex::new(Vec::new()),
            puts: Mutex::new(Vec::new()),
            deletes: Mutex::new(Vec::new()),
            put_error: Mutex::new(None),
            events: vec![
                ev(
                    Provider::Claude,
                    "acct-a",
                    "testbox",
                    ALPHA,
                    "s-alpha-1",
                    "claude-opus-5-5",
                    Duration::minutes(2),
                    1000.0,
                    false,
                ),
                ev(
                    Provider::Claude,
                    "acct-a",
                    "testbox",
                    ALPHA,
                    "s-alpha-1",
                    "claude-opus-5-5",
                    Duration::days(2),
                    200.50,
                    false,
                ),
                ev(
                    Provider::Codex,
                    "acct-b",
                    "laptop",
                    BETA,
                    "s-beta-1",
                    "gpt-6.2-sol",
                    Duration::days(3),
                    34.06,
                    false,
                ),
                // Outside the default 7-day range; estimated.
                ev(
                    Provider::Claude,
                    "acct-a",
                    "testbox",
                    ALPHA,
                    "s-alpha-old",
                    "claude-haiku-5-5",
                    Duration::days(20),
                    10.0,
                    true,
                ),
            ],
            phase3: true,
        };
        *fake.allocs.lock().unwrap() = vec![
            fake.allocation(NodeId::Project(ALPHA.into()), AllocWindow::Weekly, 1000.0),
            fake.allocation(NodeId::Project(BETA.into()), AllocWindow::Day, 40.0),
            fake.allocation(
                NodeId::Account {
                    provider: Provider::Claude,
                    account_id: "acct-a".into(),
                },
                AllocWindow::Month,
                5000.0,
            ),
        ];
        fake
    }

    fn puts(&self) -> Vec<AllocationInput> {
        self.puts.lock().unwrap().clone()
    }

    fn deletes(&self) -> Vec<AllocationKey> {
        self.deletes.lock().unwrap().clone()
    }

    /// An older server without the phase-3 endpoints.
    fn old_server() -> Fake {
        Fake {
            phase3: false,
            ..Fake::new()
        }
    }

    fn require_phase3(&self) -> ApiResult<()> {
        if self.phase3 {
            Ok(())
        } else {
            Err(ApiError::unavailable("404 Not Found"))
        }
    }

    fn group_key(e: &Ev, dims: &[Dim]) -> BTreeMap<Dim, String> {
        dims.iter()
            .map(|d| {
                let v = match d {
                    Dim::Provider => e.provider.to_string(),
                    Dim::Account => e.account.into(),
                    Dim::Machine => e.machine.into(),
                    Dim::Project => e.project.into(),
                    Dim::Session => e.session.into(),
                    Dim::Model => e.model.into(),
                    Dim::Branch => e.branch.into(),
                    Dim::Tag => e.tag.into(),
                    Dim::Pane => e.pane.into(),
                };
                (*d, v)
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn forecast_row(
        &self,
        provider: Provider,
        account: &str,
        minutes: u64,
        scope: &str,
        used: f64,
        pace: Option<f64>,
        runs_out: Option<Duration>,
        stale: bool,
    ) -> WindowForecast {
        WindowForecast {
            provider,
            account_id: Some(account.into()),
            window: WindowKind::from_minutes(minutes),
            window_minutes: minutes,
            scope: scope.into(),
            plan: None,
            used_percent: used,
            observed_at: self.now - Duration::minutes(5),
            resets_at: Some(if stale {
                self.now - Duration::hours(1)
            } else {
                self.now + Duration::days(3)
            }),
            window_start: None,
            elapsed_fraction: None,
            pace: pace.filter(|_| !stale),
            rate_percent_per_hour: pace.map(|p| p * 0.6),
            projected_at_reset: pace.map(|p| p * 100.0),
            runs_out_at: runs_out.map(|d| self.now + d),
            basis: if stale {
                ForecastBasis::Insufficient
            } else if provider == Provider::Claude {
                ForecastBasis::WindowAverage
            } else {
                ForecastBasis::Readings
            },
            stale,
            readings: 3,
        }
    }

    fn allocation(&self, node: NodeId, window: AllocWindow, usd: f64) -> Allocation {
        Allocation {
            node,
            window,
            limit: Limit::Usd(usd),
            note: None,
            updated_at: self.now - Duration::days(1),
            updated_on: "testbox".into(),
        }
    }

    fn tokens(cost: f64) -> TokenCounts {
        TokenCounts {
            input: 1_000,
            cache_read: (cost * 10_000.0) as u64,
            output: 2_000,
            ..Default::default()
        }
    }

    fn session(&self, id: &str) -> Option<Session> {
        let mk = |id: &str,
                  provider,
                  kind,
                  parent: Option<&str>,
                  title: Option<&str>,
                  agent: Option<&str>,
                  machine: &str,
                  project: &str,
                  model: &str,
                  last: Duration,
                  cost: f64| Session {
            provider,
            session_id: id.into(),
            kind,
            parent_session_id: parent.map(Into::into),
            agent_name: agent.map(Into::into),
            account_id: Some("acct-a".into()),
            machine: machine.into(),
            cwd: Some("/work".into()),
            project_id: Some(project.into()),
            git_branch: Some("main".into()),
            title: title.map(Into::into),
            models: vec![model.into()],
            started_at: Some(self.now - Duration::days(2)),
            last_at: Some(self.now - last),
            tokens: Fake::tokens(cost),
            cost: Cost {
                output: cost,
                ..Default::default()
            },
            reported_cost_usd: None,
            launches: Vec::new(),
        };
        Some(match id {
            "s-alpha-1" => mk(
                id,
                Provider::Claude,
                SessionKind::Main,
                None,
                Some("Refactor parser"),
                None,
                "testbox",
                ALPHA,
                "claude-opus-5-5",
                Duration::minutes(2),
                1200.50,
            ),
            "s-alpha-1-x" => mk(
                id,
                Provider::Claude,
                SessionKind::Subagent,
                Some("s-alpha-1"),
                None,
                Some("agent-explorer"),
                "testbox",
                ALPHA,
                "claude-haiku-5-5",
                Duration::minutes(3),
                12.25,
            ),
            "s-beta-1" => mk(
                id,
                Provider::Codex,
                SessionKind::Main,
                None,
                None,
                None,
                "laptop",
                BETA,
                "gpt-6.2-sol",
                Duration::days(3),
                34.06,
            ),
            _ => return None,
        })
    }

    fn matches(e: &Ev, filter: &[NodeId]) -> bool {
        let mut by_kind: BTreeMap<&str, bool> = BTreeMap::new();
        for f in filter {
            let ok = match f {
                NodeId::Provider(p) => e.provider == *p,
                NodeId::Account {
                    provider,
                    account_id,
                } => e.provider == *provider && e.account == account_id,
                NodeId::Machine(m) => e.machine == m,
                NodeId::Project(p) => e.project == p,
                NodeId::Session {
                    provider,
                    session_id,
                } => e.provider == *provider && e.session == session_id,
                NodeId::Model(m) => e.model == m,
                NodeId::Pane(b) => e.pane == b,
                NodeId::Tag(t) => tracti_model::tag_matches(e.tag, t),
                _ => false,
            };
            *by_kind.entry(f.kind()).or_default() |= ok;
        }
        by_kind.values().all(|v| *v)
    }
}

/// Bucket start and dimension values of one usage row.
type GroupKey = (Option<DateTime<Utc>>, BTreeMap<Dim, String>);

fn empty_row() -> UsageRow {
    UsageRow {
        key: BTreeMap::new(),
        bucket_start: None,
        tokens: TokenCounts::default(),
        cost: Cost::default(),
        requests: 0,
        unpriced_requests: 0,
        estimated_requests: 0,
        last_at: None,
        sessions: 0,
    }
}

fn add(r: &mut UsageRow, e: &Ev) {
    r.tokens += Fake::tokens(e.cost);
    r.cost += Cost {
        output: e.cost,
        estimated: e.estimated,
        ..Default::default()
    };
    r.requests += 1;
    r.estimated_requests += u64::from(e.estimated);
    r.last_at = r.last_at.max(Some(e.ts));
}

impl TractiApi for Fake {
    fn available_update(
        &self,
        _: &str,
        _: tracti_model::UpdateChannel,
    ) -> ApiResult<Option<tracti_model::Release>> {
        Ok(Some(tracti_model::Release {
            tag: "v2.0.0".into(),
        }))
    }

    fn usage(&self, q: &UsageQuery) -> ApiResult<UsageTable> {
        let mut groups: BTreeMap<GroupKey, UsageRow> = BTreeMap::new();
        let mut sessions: BTreeMap<GroupKey, BTreeSet<&str>> = BTreeMap::new();
        let mut all_sessions: BTreeSet<&str> = BTreeSet::new();
        for e in &self.events {
            if q.from.is_some_and(|f| e.ts < f) || !Fake::matches(e, &q.filter) {
                continue;
            }
            let key = Fake::group_key(e, &q.group_by);
            let bucket = q.bucket.map(|b| {
                let step = match b {
                    Bucket::Hour => 3600,
                    Bucket::Day => 86_400,
                    Bucket::Week => 7 * 86_400,
                };
                let off = q.tz_offset_secs as i64;
                let t = (e.ts.timestamp() + off).div_euclid(step) * step - off;
                DateTime::from_timestamp(t, 0).expect("valid")
            });
            sessions
                .entry((bucket, key.clone()))
                .or_default()
                .insert(e.session);
            all_sessions.insert(e.session);
            let row = groups
                .entry((bucket, key.clone()))
                .or_insert_with(|| UsageRow {
                    key,
                    bucket_start: bucket,
                    ..empty_row()
                });
            add(row, e);
        }
        let mut rows: Vec<UsageRow> = groups
            .into_iter()
            .map(|(k, mut r)| {
                r.sessions = sessions.get(&k).map_or(0, |s| s.len() as u64);
                r
            })
            .collect();
        rows.sort_by(|a, b| {
            a.bucket_start
                .cmp(&b.bucket_start)
                .then(b.cost.total().total_cmp(&a.cost.total()))
        });
        let mut total = empty_row();
        for r in &rows {
            total.tokens += r.tokens;
            total.cost += r.cost;
            total.requests += r.requests;
            total.estimated_requests += r.estimated_requests;
        }
        total.sessions = all_sessions.len() as u64;
        if let Some(l) = q.limit {
            rows.truncate(l);
        }
        let pane = |block: &str, label: Option<&str>, rex: Option<&str>| tracti_model::PaneInfo {
            block: block.into(),
            label: label.map(Into::into),
            rex_session: rex.map(Into::into),
            last_launch: self.now - Duration::days(3),
        };
        let panes = if q.group_by.contains(&Dim::Pane)
            || q.filter.iter().any(|n| matches!(n, NodeId::Pane(_)))
        {
            vec![
                pane("block:a1", Some("cc:refactor"), Some("session:main")),
                pane("block:b2", None, None),
            ]
        } else {
            Vec::new()
        };
        Ok(UsageTable {
            query: q.clone(),
            rows,
            total,
            panes,
        })
    }

    fn sessions(&self, q: &SessionQuery) -> ApiResult<Vec<Session>> {
        let mut ids = vec!["s-alpha-1", "s-beta-1"];
        if q.include_children {
            ids.push("s-alpha-1-x");
        }
        let mut out: Vec<Session> = ids.into_iter().filter_map(|i| self.session(i)).collect();
        match q.filter.first() {
            Some(NodeId::Session { session_id, .. }) => out.retain(|s| {
                s.session_id == *session_id || s.parent_session_id.as_ref() == Some(session_id)
            }),
            Some(NodeId::Pane(b)) => out.retain(|s| {
                let root = s.parent_session_id.as_deref().unwrap_or(&s.session_id);
                launch_of(root).0 == b
            }),
            _ => {}
        }
        if q.live {
            out.retain(|s| {
                s.last_at
                    .is_some_and(|t| self.now - t < Duration::minutes(10))
            });
        }
        Ok(out)
    }

    fn session(&self, _p: Provider, id: &str) -> ApiResult<Session> {
        Fake::session(self, id).ok_or_else(|| ApiError::not_found(format!("no session {id}")))
    }

    fn tree(&self, _q: &TreeQuery) -> ApiResult<TreeNode> {
        let node = |id: Option<NodeId>, kind, label: &str, cost: f64, children| TreeNode {
            id,
            kind,
            label: label.into(),
            tokens: Fake::tokens(cost),
            cost: Cost {
                output: cost,
                ..Default::default()
            },
            requests: 3,
            last_at: Some(self.now - Duration::minutes(2)),
            children,
            plan: None,
        };
        let sess = |id: &str| NodeId::Session {
            provider: Provider::Claude,
            session_id: id.into(),
        };
        Ok(node(
            None,
            TreeNodeKind::Root,
            "all",
            1234.56,
            vec![
                node(
                    Some(NodeId::Account {
                        provider: Provider::Claude,
                        account_id: "acct-a".into(),
                    }),
                    TreeNodeKind::Account,
                    "claude · Max · acct-a",
                    1200.50,
                    vec![node(
                        Some(NodeId::Project(ALPHA.into())),
                        TreeNodeKind::Project,
                        "alpha",
                        1200.50,
                        vec![node(
                            Some(sess("s-alpha-1")),
                            TreeNodeKind::Session,
                            "Refactor parser",
                            1200.50,
                            vec![node(
                                Some(sess("s-alpha-1-x")),
                                TreeNodeKind::Session,
                                "agent-explorer",
                                12.25,
                                vec![],
                            )],
                        )],
                    )],
                ),
                node(
                    Some(NodeId::Account {
                        provider: Provider::Codex,
                        account_id: "acct-b".into(),
                    }),
                    TreeNodeKind::Account,
                    "codex · Plus · acct-b",
                    34.06,
                    vec![node(
                        Some(NodeId::Project(BETA.into())),
                        TreeNodeKind::Project,
                        "beta",
                        34.06,
                        vec![],
                    )],
                ),
            ],
        ))
    }

    fn accounts(&self) -> ApiResult<Vec<Account>> {
        let a = |provider, id: &str, plan: &str, machine: &str| Account {
            provider,
            account_id: id.into(),
            plan: Some(plan.into()),
            tier: None,
            label: None,
            machines: vec![machine.into()],
            source: None,
            plan_history: vec![],
            detected_at: self.now,
        };
        Ok(vec![
            a(Provider::Claude, "acct-a", "Max", "testbox"),
            a(Provider::Codex, "acct-b", "Plus", "laptop"),
        ])
    }

    fn machines(&self) -> ApiResult<Vec<Machine>> {
        Ok(self.status()?.machines)
    }

    fn projects(&self, _q: &RangeQuery) -> ApiResult<Vec<ProjectSummary>> {
        let p = |id: &str, name: &str, cost: f64, machine: &str| ProjectSummary {
            project: Project {
                id: id.into(),
                name: name.into(),
                root: None,
                remote: None,
            },
            sessions: 1,
            machines: vec![machine.into()],
            tokens: Fake::tokens(cost),
            cost: Cost {
                output: cost,
                ..Default::default()
            },
            last_active: Some(self.now - Duration::hours(1)),
        };
        Ok(vec![
            p(ALPHA, "alpha", 1200.50, "testbox"),
            p(BETA, "beta", 34.06, "laptop"),
        ])
    }

    fn unresolved(&self, _q: &RangeQuery) -> ApiResult<Vec<UnresolvedDir>> {
        Ok(vec![UnresolvedDir {
            cwd: "/tmp/scratch".into(),
            machine: "testbox".into(),
            sessions: 2,
            cost: Cost {
                output: 5.0,
                ..Default::default()
            },
        }])
    }

    fn meters(&self) -> ApiResult<Vec<MeterWindow>> {
        let m = |provider, window, minutes, pct| MeterWindow {
            provider,
            account_id: None,
            window,
            window_minutes: minutes,
            scope: String::new(),
            used_percent: pct,
            resets_at: Some(self.now + Duration::hours(3)),
            observed_at: self.now,
            plan: None,
            source: "test".into(),
            machine: "testbox".into(),
        };
        Ok(vec![
            m(Provider::Claude, WindowKind::FiveHour, 300, 42.0),
            m(Provider::Codex, WindowKind::Weekly, 10080, 86.0),
        ])
    }

    fn pricing(&self) -> ApiResult<Vec<tracti_model::PricingTable>> {
        Ok(Vec::new())
    }
    fn status(&self) -> ApiResult<Status> {
        let m = |name: &str, os: Option<&str>, push: Option<Duration>| Machine {
            name: name.into(),
            hostname: name.into(),
            first_seen: self.now - Duration::days(30),
            last_seen: self.now - Duration::minutes(1),
            os: os.map(Into::into),
            version: Some("0.1.0".into()),
            last_sync: push.map(|d| self.now - d),
        };
        Ok(Status {
            source: DataSource::Local,
            machine: "testbox".into(),
            version: "0.1.0".into(),
            now: self.now,
            db_id: "db".into(),
            machines: vec![
                m("testbox", Some("linux"), None),
                m("laptop", Some("macos"), Some(Duration::minutes(5))),
                m("desk", Some("linux"), Some(Duration::hours(3))),
            ],
            peers: vec![
                tracti_model::PeerStatus {
                    peer: "me@laptop".into(),
                    machine: Some("laptop".into()),
                    last_pull: Some(self.now - Duration::minutes(5)),
                    last_attempt: Some(self.now - Duration::minutes(5)),
                    last_error: None,
                },
                tracti_model::PeerStatus {
                    peer: "me@desk".into(),
                    machine: Some("desk".into()),
                    last_pull: Some(self.now - Duration::hours(3)),
                    last_attempt: Some(self.now - Duration::minutes(1)),
                    last_error: Some("ssh to me@desk failed: timed out".into()),
                },
            ],
            meter_polls: Vec::new(),
        })
    }
    fn meter_history(
        &self,
        _: &tracti_model::MeterHistoryQuery,
    ) -> ApiResult<Vec<tracti_model::MeterSeries>> {
        Ok(Vec::new())
    }
    /// A busy machine: Claude weekly and its Fable-scoped limit running out,
    /// a surface share (which must not show as a limit), a stale Codex
    /// 5-hour window and Codex weekly on pace.
    /// Two early resets of the Codex weekly window (inside the range only
    /// when it starts before them).
    fn resets(&self, q: &tracti_model::ResetsQuery) -> ApiResult<tracti_model::Resets> {
        let early = |days: i64, before: f64| tracti_model::UnscheduledReset {
            provider: Provider::Codex,
            account_id: Some("acct-b".into()),
            window: WindowKind::Weekly,
            window_minutes: 10080,
            scope: String::new(),
            plan: None,
            reset_by: self.now - Duration::days(days),
            scheduled_at: self.now - Duration::days(days) + Duration::days(4),
            before_percent: before,
            before_observed: self.now - Duration::days(days) - Duration::hours(1),
            after_percent: 0.0,
            after_observed: self.now - Duration::days(days),
        };
        let unscheduled = [early(2, 40.0), early(5, 22.0)]
            .into_iter()
            .filter(|u| q.from.is_none_or(|f| u.reset_by >= f))
            .collect();
        Ok(tracti_model::Resets {
            upcoming: Vec::new(),
            unscheduled,
        })
    }
    fn forecast(&self, _: &ForecastQuery) -> ApiResult<Vec<WindowForecast>> {
        self.require_phase3()?;
        let (c, x) = (Provider::Claude, Provider::Codex);
        Ok(vec![
            self.forecast_row(
                c,
                "acct-a",
                10080,
                "",
                40.0,
                Some(1.8),
                Some(Duration::days(2)),
                false,
            ),
            self.forecast_row(
                c,
                "acct-a",
                10080,
                "model:Fable",
                61.0,
                Some(2.6),
                Some(Duration::days(1)),
                false,
            ),
            self.forecast_row(
                c,
                "acct-a",
                10080,
                "surface:claude_code",
                41.0,
                Some(1.9),
                None,
                false,
            ),
            self.forecast_row(x, "acct-b", 300, "", 51.0, None, None, true),
            self.forecast_row(x, "acct-b", 10080, "", 91.0, Some(1.1), None, false),
        ])
    }

    fn misc(&self, _: &MiscQuery) -> ApiResult<Vec<MiscEstimate>> {
        self.require_phase3()?;
        let est = |provider, account: &str, used: f64| MiscEstimate {
            scope: String::new(),
            incomplete: false,
            provider,
            account_id: account.into(),
            window_minutes: 10080,
            window_start: None,
            resets_at: Some(self.now + Duration::days(3)),
            used_percent: used,
            local_cost_usd: 34.0,
            calibration: None,
            explained_percent: None,
            misc_percent: None,
            misc_low: None,
            misc_high: None,
            surfaces: Vec::new(),
            confidence: Confidence::None,
            plan: None,
            observed_at: Some(self.now),
            other_surfaces_percent: None,
            untracked_code_percent: None,
        };
        let surface = |s: &str, p: f64| SurfaceShare {
            surface: s.into(),
            percent: p,
        };
        Ok(vec![
            MiscEstimate {
                misc_low: Some(0.0),
                surfaces: vec![
                    surface("claude_code", 41.0),
                    surface("chat", 0.0),
                    surface("cowork", 0.0),
                    surface("other", 0.0),
                ],
                other_surfaces_percent: Some(0.0),
                ..est(Provider::Claude, "acct-a", 40.0)
            },
            MiscEstimate {
                explained_percent: Some(66.0),
                misc_percent: Some(25.3),
                misc_low: Some(20.1),
                misc_high: Some(32.4),
                confidence: Confidence::High,
                ..est(Provider::Codex, "acct-b", 91.0)
            },
        ])
    }

    /// Grouped like `usage`; Claude usage saves on cache and is 30%
    /// subagents, Codex usage pays more for cache writes than it saves.
    fn efficiency(&self, q: &EfficiencyQuery) -> ApiResult<EfficiencyTable> {
        self.require_phase3()?;
        #[derive(Default)]
        struct Acc {
            tokens: TokenCounts,
            cost: Cost,
            requests: u64,
            saved: f64,
            subagent: f64,
            models: BTreeMap<String, f64>,
        }
        let row = |key: BTreeMap<Dim, String>, a: &Acc| {
            let total = a.cost.total();
            let mut models: Vec<ModelShare> = a
                .models
                .iter()
                .map(|(m, c)| ModelShare {
                    model: m.clone(),
                    cost_usd: *c,
                    share: if total > 0.0 { c / total } else { 0.0 },
                })
                .collect();
            models.sort_by(|x, y| y.cost_usd.total_cmp(&x.cost_usd));
            EfficiencyRow {
                key,
                tokens: a.tokens,
                cost: a.cost,
                requests: a.requests,
                unpriced_requests: 0,
                estimated_requests: 0,
                cache_hit_ratio: a.tokens.cache_hit_ratio(),
                cache_savings_usd: a.saved,
                subagent_cost_share: (total > 0.0).then_some(a.subagent / total),
                output_ratio: Some(0.004),
                models,
            }
        };
        let mut groups: BTreeMap<BTreeMap<Dim, String>, Acc> = BTreeMap::new();
        let mut all = Acc::default();
        for e in &self.events {
            if q.from.is_some_and(|f| e.ts < f) || !Fake::matches(e, &q.filter) {
                continue;
            }
            let (saved, sub) = match e.provider {
                Provider::Claude => (e.cost * 8.0, e.cost * 0.3),
                _ => (-1.5, 0.0),
            };
            for a in [
                groups.entry(Fake::group_key(e, &q.group_by)).or_default(),
                &mut all,
            ] {
                a.tokens += Fake::tokens(e.cost);
                a.cost += Cost {
                    output: e.cost,
                    estimated: e.estimated,
                    ..Default::default()
                };
                a.requests += 1;
                a.saved += saved;
                a.subagent += sub;
                *a.models.entry(e.model.into()).or_default() += e.cost;
            }
        }
        let mut rows: Vec<EfficiencyRow> = groups.iter().map(|(k, a)| row(k.clone(), a)).collect();
        rows.sort_by(|a, b| b.cost.total().total_cmp(&a.cost.total()));
        Ok(EfficiencyTable {
            query: q.clone(),
            rows,
            total: row(BTreeMap::new(), &all),
        })
    }

    fn allocations(&self) -> ApiResult<Vec<Allocation>> {
        self.require_phase3()?;
        Ok(self.allocs.lock().unwrap().clone())
    }

    fn put_allocation(&self, a: &AllocationInput) -> ApiResult<Allocation> {
        self.require_phase3()?;
        self.puts.lock().unwrap().push(a.clone());
        if let Some(e) = self.put_error.lock().unwrap().clone() {
            return Err(ApiError::invalid(e));
        }
        let stored = Allocation {
            limit: a.limit,
            ..self.allocation(a.node.clone(), a.window, 0.0)
        };
        let mut allocs = self.allocs.lock().unwrap();
        allocs.retain(|x| !(x.node == a.node && x.window == a.window));
        allocs.push(stored.clone());
        Ok(stored)
    }

    fn delete_allocation(&self, k: &AllocationKey) -> ApiResult<()> {
        self.require_phase3()?;
        self.deletes.lock().unwrap().push(k.clone());
        let mut allocs = self.allocs.lock().unwrap();
        let before = allocs.len();
        allocs.retain(|x| !(x.node == k.node && x.window == k.window));
        if allocs.len() == before {
            return Err(ApiError::not_found(format!(
                "no {} allocation on {}",
                k.window, k.node
            )));
        }
        Ok(())
    }

    fn check(&self, q: &CheckQuery) -> ApiResult<CheckResult> {
        self.require_phase3()?;
        assert!(q.own_only, "the TUI checks each node's own allocations");
        let statuses: Vec<AllocationStatus> = self
            .allocations()?
            .into_iter()
            .filter(|a| a.node == q.node)
            .map(|a| {
                let used = match &a.node {
                    NodeId::Project(p) if p == ALPHA => 1200.50,
                    NodeId::Project(_) => 34.06,
                    _ => 1234.56,
                };
                // Percent limits have no calibration here.
                let fraction = match a.limit {
                    Limit::Usd(limit) => Some(used / limit),
                    Limit::Percent(_) => None,
                };
                AllocationStatus {
                    pool: None,
                    allocation: a,
                    window_start: None,
                    window_end: None,
                    basis: WindowBasis::Calendar,
                    account: None,
                    used_usd: used,
                    used_percent: None,
                    percent_source: None,
                    fraction,
                    state: match fraction {
                        None => AllocState::Unknown,
                        Some(f) if f >= 1.0 => AllocState::Over,
                        Some(f) if f >= 0.8 => AllocState::Warn,
                        Some(_) => AllocState::Ok,
                    },
                    note: None,
                }
            })
            .collect();
        let state = statuses
            .iter()
            .map(|s| s.state)
            .find(|s| *s != AllocState::Ok)
            .unwrap_or(AllocState::Ok);
        Ok(CheckResult {
            node: q.node.clone(),
            chain: vec![q.node.clone()],
            state,
            statuses,
            warnings: Vec::new(),
        })
    }

    /// testbox reports (two GPUs, a hot CPU); laptop runs an older tracti.
    fn system(&self, q: &tracti_model::SystemQuery) -> ApiResult<Vec<tracti_model::MachineSystem>> {
        use tracti_model::{CpuStats, DiskStats, GpuStats, GpuVendor, LoadAvg, MemStats};
        if !self.phase3 {
            return Err(ApiError::not_found("no such endpoint"));
        }
        const G: u64 = 1 << 30;
        let gpu = |name: &str, usage, used, total, temp| GpuStats {
            name: name.into(),
            vendor: GpuVendor::Nvidia,
            usage_pct: Some(usage),
            mem_used: Some(used * G),
            mem_total: Some(total * G),
            temp_c: Some(temp),
            power_w: Some(200.0),
        };
        let latest = tracti_model::SystemSample {
            at: self.now - Duration::seconds(5),
            cpu: CpuStats {
                model: Some("AMD Ryzen 9 9950X3D 16-Core Processor".into()),
                cores: 32,
                usage_pct: Some(42.0),
                load: Some(LoadAvg {
                    one: 4.5,
                    five: 4.0,
                    fifteen: 3.0,
                }),
                temp_c: Some(91.0),
            },
            memory: MemStats {
                used: 21 * G,
                total: 64 * G,
                swap_used: 0,
                swap_total: 8 * G,
            },
            disk: Some(DiskStats {
                mount: "/".into(),
                used: 500 * G,
                total: 1000 * G,
            }),
            gpus: vec![
                gpu("AMD Radeon", 3.0, 0, 2, 50.0),
                gpu("NVIDIA GeForce RTX 5080", 97.0, 11, 16, 66.0),
            ],
            uptime_secs: Some(86_400 * 2 + 3600 * 5),
        };
        let history = if q.history_from.is_some() {
            (0..30)
                .map(|i| {
                    let mut p = latest.point();
                    p.at = self.now - Duration::minutes(i * 2);
                    p.cpu_pct = Some((i * 3) as f32);
                    p
                })
                .rev()
                .collect()
        } else {
            Vec::new()
        };
        Ok(vec![
            tracti_model::MachineSystem {
                machine: "laptop".into(),
                latest: None,
                history: Vec::new(),
            },
            tracti_model::MachineSystem {
                machine: "testbox".into(),
                latest: Some(latest),
                history,
            },
        ])
    }
    fn discover_peers(
        &self,
        _q: &tracti_model::DiscoverQuery,
    ) -> ApiResult<Vec<tracti_model::PeerCandidate>> {
        Ok(Vec::new())
    }
    fn probe_peer(&self, _p: &tracti_model::PeerInput) -> ApiResult<tracti_model::Probe> {
        Err(ApiError::not_found("no such peer"))
    }
    fn add_peer(&self, _p: &tracti_model::PeerInput) -> ApiResult<tracti_model::PeerCandidate> {
        Err(ApiError::forbidden("read-only fake"))
    }
    fn remove_peer(&self, _k: &tracti_model::PeerKey) -> ApiResult<()> {
        Err(ApiError::forbidden("read-only fake"))
    }
}

// ------------------------------------------------------------ helpers

/// Run requests synchronously through the worker logic, applying replies
/// (and any follow-up requests) until quiet.
fn pump(app: &mut App, api: &dyn TractiApi, reqs: Vec<Request>) {
    let mut queue = reqs;
    let mut rounds = 0;
    while !queue.is_empty() {
        rounds += 1;
        assert!(rounds < 20, "requests never settle");
        let (rescan, jobs) = worker::coalesce(std::mem::take(&mut queue));
        if rescan {
            queue.extend(app.apply(Reply {
                slot: Slot::Scan,
                generation: 0,
                result: Ok(Payload::Scanned(1)),
            }));
        }
        for (slot, generation, job) in jobs {
            let result = worker::execute(api, &job);
            queue.extend(app.apply(Reply {
                slot,
                generation,
                result,
            }));
        }
    }
}

fn key(app: &mut App, api: &dyn TractiApi, code: KeyCode) {
    let reqs = app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
    pump(app, api, reqs);
}

fn ch(app: &mut App, api: &dyn TractiApi, c: char) {
    key(app, api, KeyCode::Char(c));
}

/// The Sessions tab's flat list (from any tab or view).
fn flat(app: &mut App, api: &dyn TractiApi) {
    ch(app, api, '2');
    if !app.sessions.flat {
        ch(app, api, 'v');
    }
}

fn loaded() -> (App, Fake) {
    let fake = Fake::new();
    let mut app = App::new(false);
    let first = app.startup();
    pump(&mut app, &fake, first);
    (app, fake)
}

fn render(app: &mut App, w: u16, h: u16) -> String {
    let mut term = Terminal::new(TestBackend::new(w, h)).expect("terminal");
    term.draw(|f| ui::draw(f, app)).expect("draw");
    let buf = term.backend().buffer();
    let mut out = String::new();
    for y in 0..h {
        for x in 0..w {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

fn assert_has(screen: &str, needle: &str) {
    assert!(
        screen.contains(needle),
        "expected {needle:?} on screen:\n{screen}"
    );
}

const SIZES: [(u16, u16); 2] = [(80, 24), (160, 40)];

// ------------------------------------------------------------ render tests

#[test]
fn overview_renders_header_costs_chart_and_gauges() {
    let (mut app, _fake) = loaded();
    for (w, h) in SIZES {
        let s = render(&mut app, w, h);
        assert_has(&s, "$1,234.56 · 7d"); // total in range, cents shown
        assert_has(&s, "1 unreachable");
        assert_has(&s, "● 3 machines");
        assert_has(&s, "PLANS");
        // Usage by provider beside the stacked token chart.
        // The totals are in the header, not repeated after USAGE.
        assert_has(&s, "USAGE");
        assert!(!s.contains("USAGE  12.4M"), "{s}");
        assert_has(&s, "DAILY TOKENS  peak 10.0M");
        assert_has(&s, "█"); // the chart drew columns
        let claude = s.lines().find(|l| l.contains("● claude")).expect("legend");
        assert_has(claude, "1 sess");
        assert_has(claude, "97%");
        assert_has(claude, "$1,201");
        let tabs = s
            .lines()
            .nth(1)
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>();
        assert_eq!(
            tabs.join(" "),
            "Overview Sessions Projects Models Machines Explore Efficiency Compute Usage"
        );
        // Global keys moved to the help; the footer keeps range and help.
        assert_has(&s, "r range   ? help");
        assert!(!s.contains("api-equiv"), "{s}");
    }
    // Wide and tall: three share panels in a row, then recent sessions.
    let s = render(&mut app, 160, 40);
    let heads = s.lines().find(|l| l.contains("PROJECTS")).expect("panels");
    assert_has(heads, "MACHINES");
    assert_has(heads, "MODELS");
    let alpha = s
        .lines()
        .find(|l| l.contains(" alpha "))
        .expect("alpha row");
    assert_has(alpha, "█");
    assert_has(alpha, "97%");
    assert_has(alpha, "$1,201");
    assert_has(alpha, "testbox"); // machines beside projects
    assert_has(alpha, "claude-opus-5-5"); // models beside machines
    assert_has(&s, "RECENT  1 live");
    assert_has(&s, "claude  alpha  testbox  Refactor parser");
    // Narrower: models move under projects.
    let s = render(&mut app, 100, 36);
    let heads = s.lines().find(|l| l.contains("PROJECTS")).expect("panels");
    assert_has(heads, "MACHINES");
    assert!(!heads.contains("MODELS"), "{s}");
    assert_has(&s, "MODELS");
}

#[test]
fn overview_chart_stacks_providers_in_their_colors() {
    use crate::ui::theme::provider_color;
    let (mut app, _fake) = loaded();
    let mut term = Terminal::new(TestBackend::new(160, 40)).expect("terminal");
    term.draw(|f| ui::draw(f, &mut app)).expect("draw");
    let buf = term.backend().buffer();
    let has = |c| {
        buf.content()
            .iter()
            .any(|cell| cell.fg == c && ui::theme::glyph::V_EIGHTHS.contains(&cell.symbol()))
    };
    assert!(has(provider_color(Provider::Claude)), "claude columns");
    assert!(has(provider_color(Provider::Codex)), "codex columns");
    // Legend dots in the same colors.
    let dot = buf
        .content()
        .iter()
        .find(|c| c.symbol() == "●" && c.fg == provider_color(Provider::Codex));
    assert!(dot.is_some(), "codex legend dot");
}

#[test]
fn overview_chart_hover_and_arrows_show_a_bucket() {
    use ratatui::crossterm::event::{MouseEvent, MouseEventKind};
    let (mut app, fake) = loaded();
    render(&mut app, 160, 40);
    assert_eq!(app.chart_len, 8);
    // ← starts at the latest bucket; the label line names it.
    key(&mut app, &fake, KeyCode::Left);
    assert_eq!(app.chart_cursor, Some(7));
    key(&mut app, &fake, KeyCode::Left);
    assert_eq!(app.chart_cursor, Some(6));
    key(&mut app, &fake, KeyCode::Right);
    key(&mut app, &fake, KeyCode::Right);
    assert_eq!(app.chart_cursor, Some(7), "stops at the latest");
    let s = render(&mut app, 160, 40);
    let head = s
        .lines()
        .find(|l| l.contains("DAILY TOKENS"))
        .expect("chart");
    assert!(!head.contains("peak"), "{head}");
    assert_has(head, "● ");
    assert_has(head, "$");
    key(&mut app, &fake, KeyCode::Esc);
    assert_eq!(app.chart_cursor, None);
    // Hovering a column picks its bucket; moving off clears it.
    let lay = app.chart;
    let mv = |col, row| MouseEvent {
        kind: MouseEventKind::Moved,
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    };
    assert!(app.on_mouse(mv(lay.area.x, lay.area.y)));
    assert_eq!(app.chart_cursor, Some(lay.first));
    assert!(!app.on_mouse(mv(lay.area.x, lay.area.y)), "no change");
    assert!(app.on_mouse(mv(0, 0)));
    assert_eq!(app.chart_cursor, None);
}

#[test]
fn share_panels_list_misc_last_and_estimated() {
    let (mut app, _fake) = loaded();
    app.overview.as_mut().expect("overview").misc_usd = Some(400.0);
    let s = render(&mut app, 160, 40);
    let rows: Vec<&str> = s
        .lines()
        .skip_while(|l| !l.contains("PROJECTS"))
        .take(4)
        .collect();
    // alpha, beta, then misc on both the projects and machines sides.
    assert_has(rows[3], "misc");
    assert_has(rows[3], "░");
    assert_has(rows[3], "~$400");
    assert_eq!(rows[3].matches("misc").count(), 2, "{s}");
    // Shares count misc: alpha is $1,201 of $1,635.
    assert_has(rows[1], "73%");
    // Totals never include it.
    assert_has(&s, "$1,234.56 · 7d");
}

#[test]
fn plan_meters_show_scopes_pace_and_runout() {
    let (mut app, _fake) = loaded();
    for (w, h) in SIZES {
        let s = render(&mut app, w, h);
        // One card per account; one row per limit, the model-scoped one
        // named by its model.
        assert_has(&s, "claude Max");
        assert_has(&s, "codex Plus");
        assert_has(&s, "weekly ━");
        assert_has(&s, "Fable  ━");
        // Pace is text beside the percentage; the meter has no tick.
        let fable = s.lines().find(|l| l.starts_with(" Fable")).expect("fable");
        assert_has(fable, "2.6× pace");
        assert!(!s.contains(['╋', '┼']), "{s}");
        // Claude's forecasts come from the window average: marked `~`.
        assert_has(&s, "out ~");
        assert_has(&s, "↻ 2d");
        // The stale 5-hour window: no value, no pace.
        assert_has(&s, "↻ reset");
        assert!(!s.contains("51%"), "{s}");
        // On pace: muted, no warning; misc is not on the meters.
        let codex = s.lines().find(|l| l.contains("91%")).expect("codex weekly");
        assert_has(codex, "1.1× pace");
        assert!(!s.contains("misc"), "{s}");
        // Surface shares are not limits.
        assert!(!s.contains("claude_code"), "surface shown as a meter:\n{s}");
    }
    // Wide: cards side by side.
    let wide = render(&mut app, 160, 40);
    let line = wide
        .lines()
        .find(|l| l.contains("claude Max"))
        .expect("titles");
    assert_has(line, "codex Plus");
}

#[test]
fn one_limit_can_show_two_quota_pools_without_counting_a_second_limit() {
    use tracti_model::QuotaPool;

    let (mut app, fake) = loaded();
    ch(&mut app, &fake, '2');
    let id: NodeId = "acct:antigravity:agy".parse().unwrap();
    let root = app.tree.root.as_mut().unwrap();
    root.children[0].id = Some(id.clone());
    root.children[0].label = "Antigravity".into();
    let alerts = app.alerts.as_mut().unwrap();
    let mut over = alerts.statuses[0].clone();
    over.allocation.node = id.clone();
    over.allocation.limit = Limit::Percent(80.);
    over.allocation.window = AllocWindow::FiveHour;
    over.pool = Some(QuotaPool::ThirdParty);
    over.used_percent = Some(90.);
    over.fraction = Some(90. / 80.);
    over.state = AllocState::Over;
    let mut ok = over.clone();
    ok.pool = Some(QuotaPool::Gemini);
    ok.used_percent = Some(30.);
    ok.fraction = Some(30. / 80.);
    ok.state = AllocState::Ok;
    alerts.allocations = vec![over.allocation.clone()];
    alerts.statuses = vec![over.clone(), ok];
    assert_eq!(alerts.limit_summary(&id), Some((&over, 0)));
    let s = render(&mut app, 160, 40);
    assert_has(&s, "Claude/GPT over");
    assert_has(&s, "Gemini 30.0%");
    assert!(!s.contains("5h 112% +1"), "{s}");
}

#[test]
fn allocation_warnings_show_in_header_overview_and_tree() {
    let (mut app, fake) = loaded();
    let s = render(&mut app, 160, 40);
    assert_has(&s, "▲ 1 over, 1 near");
    assert_has(
        &s,
        "▲ project:alpha  $1,201 of $1,000 weekly allocation (120%)",
    );
    assert_has(
        &s,
        "▲ project:beta  $34.06 of $40.00 daily allocation (85%)",
    );
    assert!(
        !s.contains("monthly allocation"),
        "ok allocations stay quiet"
    );
    assert_has(&render(&mut app, 80, 24), "▲ 1 over, 1 near");

    ch(&mut app, &fake, '2');
    let s = render(&mut app, 160, 40);
    assert_has(&s, "limit");
    assert_has(&s, "wk 120%");
    assert_has(&s, "mo 25%"); // the account's own, fine
    let s = render(&mut app, 80, 24);
    assert_has(&s, "wk 120%");
}

#[test]
fn old_server_degrades_gracefully() {
    let fake = Fake::old_server();
    let mut app = App::new(false);
    let first = app.startup();
    pump(&mut app, &fake, first);
    let s = render(&mut app, 160, 40);
    // Meters from `meters()`, without pace.
    assert_has(&s, "no pace from this server");
    assert_has(&s, "claude");
    assert_has(&s, "5h ");
    assert_has(&s, "42%");
    assert_has(&s, "86%");
    assert!(!s.contains("misc"));
    assert!(!s.contains("allocation"));
    // The rest of the overview is intact and nothing went to the status line.
    assert_has(&s, "PROJECTS");
    assert!(app.message.is_none(), "{:?}", app.message);
    // Efficiency says why it is empty, in the view.
    ch(&mut app, &fake, '7');
    let s = render(&mut app, 80, 24);
    assert_has(&s, "efficiency unavailable: 404 Not Found");
    assert!(app.message.is_none());
    // Other tabs still work.
    ch(&mut app, &fake, '2');
    assert_has(&render(&mut app, 80, 24), "claude · Max · acct-a");
}

#[test]
fn efficiency_renders_table_total_and_detail() {
    let (mut app, fake) = loaded();
    ch(&mut app, &fake, '7');
    assert_eq!(app.tab, Tab::Efficiency);
    for (w, h) in SIZES {
        let s = render(&mut app, w, h);
        assert_has(&s, "GROUP");
        assert_has(&s, "cache hit");
        assert_has(&s, "saved");
        assert_has(&s, "subagents");
        assert!(!s.contains("out/in"), "{s}");
        assert_has(&s, "alpha");
        assert_has(&s, "beta");
        assert_has(&s, "$9,604"); // alpha's savings
        assert_has(&s, "-$1.50"); // beta pays for its cache writes
        assert_has(&s, "total");
        // Detail of the selected (top) row.
        assert_has(&s, "alpha  97% of cost");
        assert_has(&s, "saved $9,604");
        assert_has(&s, "models");
        assert_has(&s, "opus-5-5");
        assert_has(&s, "cache $0 / $0");
    }
    let s = render(&mut app, 160, 40);
    assert_has(&s, "top models");
    assert_has(&s, "tokens");
    // The selection moves the detail.
    ch(&mut app, &fake, 'j');
    let s = render(&mut app, 160, 40);
    assert_has(&s, "beta  3% of cost");
    assert_has(&s, "gpt-6.2-sol");
}

#[test]
fn estimated_cost_gets_a_tilde() {
    let (mut app, fake) = loaded();
    ch(&mut app, &fake, 'r'); // 30d now includes the estimated event
    assert_eq!(app.range, Range::Month);
    let s = render(&mut app, 80, 24);
    assert_has(&s, "· 30d");
    assert_has(&s, "~$1,244.56");
}

#[test]
fn tree_renders_labels_and_expands() {
    let (mut app, fake) = loaded();
    ch(&mut app, &fake, '2');
    for (w, h) in SIZES {
        let s = render(&mut app, w, h);
        assert_has(&s, "▾ claude · Max · acct-a");
        assert_has(&s, "▸ alpha");
        assert_has(&s, "$1,201");
        assert!(!s.contains("Refactor parser"), "sessions start collapsed");
    }
    ch(&mut app, &fake, 'e');
    let s = render(&mut app, 160, 40);
    assert_has(&s, "Refactor parser");
    assert_has(&s, "agent-explorer");
    assert_has(&s, "tokens"); // wide layout adds the tokens column
}

#[test]
fn sessions_render_with_detail_pane() {
    let (mut app, fake) = loaded();
    flat(&mut app, &fake);
    let s = render(&mut app, 80, 24);
    assert_has(&s, "Refactor parser");
    assert_has(&s, "● 2m"); // live marker
    assert_has(&s, "codex s-beta-1"); // untitled sessions show their id
    key(&mut app, &fake, KeyCode::Enter);
    for (w, h) in SIZES {
        let s = render(&mut app, w, h);
        assert_has(&s, "SESSION  claude s-alpha-1");
        assert_has(&s, "CHILDREN  1");
        assert_has(&s, "agent-explorer");
        assert_has(&s, "hit");
    }
}

#[test]
fn projects_render_with_unresolved_hint() {
    let (mut app, fake) = loaded();
    ch(&mut app, &fake, '3');
    for (w, h) in SIZES {
        let s = render(&mut app, w, h);
        assert_has(&s, "alpha");
        assert_has(&s, "$1,201");
        assert_has(
            &s,
            "· 1 directory outside any repository   tracti projects --unresolved",
        );
    }
    assert_has(&render(&mut app, 160, 40), "sessions");
}

/// Every detailed tab ends its rows with the same usage block: `tokens`
/// right before `cost` (sessions before them where rows span sessions),
/// at any width the TUI targets.
#[test]
fn detailed_tabs_share_the_usage_columns() {
    let (mut app, fake) = loaded();
    for (tab, sessions) in [
        ('2', false),
        ('v', false),
        ('3', true),
        ('4', true),
        ('5', true),
        ('6', true),
        ('7', false),
    ] {
        ch(&mut app, &fake, tab);
        for (w, h) in SIZES {
            let s = render(&mut app, w, h);
            let header = s
                .lines()
                .find(|l| l.contains(" cost") && l.contains("tokens"))
                .unwrap_or_else(|| panic!("tab {tab} at {w}: no tokens/cost header\n{s}"));
            let words: Vec<&str> = header.split_whitespace().collect();
            let at = words.iter().position(|w| *w == "cost").expect("cost");
            assert_eq!(words[at - 1], "tokens", "tab {tab} at {w}: {header}");
            if sessions {
                assert_eq!(words[at - 2], "sessions", "tab {tab} at {w}: {header}");
            }
        }
    }
}

#[test]
fn machines_render() {
    let (mut app, fake) = loaded();
    ch(&mut app, &fake, '5');
    for (w, h) in SIZES {
        let s = render(&mut app, w, h);
        assert_has(&s, "testbox's database · pulls 2 peers");
        assert_has(&s, "laptop");
        assert_has(&s, "macos");
        assert_has(&s, "5m"); // lag behind the last pull
        assert_has(&s, "▲ desk");
        assert_has(&s, "ssh to me@desk failed");
        assert_has(&s, "ACCOUNTS");
        assert_has(&s, "Max");
    }
}

#[test]
fn explore_renders_rows_and_filters() {
    let (mut app, fake) = loaded();
    ch(&mut app, &fake, '6');
    for (w, h) in SIZES {
        let s = render(&mut app, w, h);
        assert_has(&s, "all usage");
        assert!(!s.contains("time none"), "no bucket, no time label:\n{s}");
        // Grouped dimensions reversed and numbered in column order.
        assert_has(&s, "BY      provider¹   account   machine");
        assert_has(&s, "model²");
        assert_has(&s, "claude-opus-5-5");
        assert_has(&s, "gpt-6.2-sol");
        assert_has(&s, "$1,201");
        assert_has(&s, "$34.06");
        assert_has(&s, "TOTAL  $1,234.56");
        assert!(!s.contains(" req"), "{s}");
    }
    ch(&mut app, &fake, 't');
    assert_has(&render(&mut app, 160, 40), "t per hour");
    ch(&mut app, &fake, 't');
    ch(&mut app, &fake, 't');
    ch(&mut app, &fake, 't');
    key(&mut app, &fake, KeyCode::Enter); // drill into the top row
    let s = render(&mut app, 80, 24);
    // The filters read as a path.
    assert_has(&s, "all usage › provider claude › model claude-opus-5-5");
    assert_has(&s, "alpha"); // now grouped by project
    // Backspace goes up a level.
    key(&mut app, &fake, KeyCode::Backspace);
    assert_eq!(
        app.explore.filters,
        vec![NodeId::Provider(Provider::Claude)]
    );
}

#[test]
fn explore_cursor_space_and_value_picker() {
    let (mut app, fake) = loaded();
    ch(&mut app, &fake, '6');
    // → moves the cursor; space groups by the dimension under it.
    assert_eq!(app.explore.cursor_dim(), Dim::Provider);
    key(&mut app, &fake, KeyCode::Right);
    key(&mut app, &fake, KeyCode::Right);
    assert_eq!(app.explore.cursor_dim(), Dim::Machine);
    ch(&mut app, &fake, ' ');
    assert_eq!(
        app.explore.group_by,
        vec![Dim::Provider, Dim::Model, Dim::Machine]
    );
    ch(&mut app, &fake, ' ');
    assert_eq!(app.explore.group_by, vec![Dim::Provider, Dim::Model]);
    // Nothing grouped: a hint says how.
    ch(&mut app, &fake, 'p');
    ch(&mut app, &fake, 'd');
    assert_has(&render(&mut app, 160, 40), "space groups by it");
    ch(&mut app, &fake, 'd');

    // `/` lists the values of the dimension under the cursor (project).
    key(&mut app, &fake, KeyCode::Right); // cursor was moved to model by `d`
    key(&mut app, &fake, KeyCode::Left);
    key(&mut app, &fake, KeyCode::Left);
    key(&mut app, &fake, KeyCode::Left);
    assert_eq!(app.explore.cursor_dim(), Dim::Project);
    ch(&mut app, &fake, '/');
    let s = render(&mut app, 80, 24);
    assert_has(&s, "FILTER project ›");
    assert_has(&s, "alpha");
    assert_has(&s, "beta");
    // Typing narrows; keys are text while it is open.
    for c in "bet".chars() {
        ch(&mut app, &fake, c);
    }
    let names: Vec<String> = app.picker_matches().into_iter().map(|m| m.1).collect();
    assert_eq!(names, vec!["beta".to_string()]);
    key(&mut app, &fake, KeyCode::Enter);
    assert!(app.explore.picker.is_none());
    assert_eq!(app.explore.filters, vec![NodeId::Project(BETA.into())]);
    assert_eq!(app.explore.group_by, vec![Dim::Model]);
    assert_eq!(app.explore.rows().len(), 1);
    assert_has(&render(&mut app, 80, 24), "all usage › project beta");
}

#[test]
fn help_overlay_and_errors_render() {
    let (mut app, fake) = loaded();
    ch(&mut app, &fake, '?');
    assert_has(&render(&mut app, 80, 24), "keys");
    ch(&mut app, &fake, 'x'); // any key closes
    assert!(!app.show_help);
    app.error("server unreachable");
    assert_has(&render(&mut app, 80, 24), "▲ server unreachable");
}

#[test]
fn tiny_terminal_does_not_panic() {
    let (mut app, fake) = loaded();
    for c in ['1', '2', 'v', '3', '4', '5', '6'] {
        ch(&mut app, &fake, c);
        for (w, h) in [(20, 5), (40, 10), (1, 1)] {
            render(&mut app, w, h);
        }
    }
    flat(&mut app, &fake);
    key(&mut app, &fake, KeyCode::Enter);
    render(&mut app, 30, 8);
}

// ------------------------------------------------------------ state tests

/// The slots each request asks for.
fn slots(reqs: &[Request]) -> Vec<Vec<Slot>> {
    reqs.iter()
        .map(|r| r.jobs.iter().map(|(_, j)| j.slot()).collect())
        .collect()
}

#[test]
fn tab_switching_requests_the_view() {
    let mut app = App::new(false);
    let reqs = app.on_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
    assert_eq!(app.tab, Tab::Sessions, "the tree by default");
    assert_eq!(slots(&reqs), vec![vec![Slot::Tree]]);
    assert!(!reqs[0].rescan, "navigation never rescans");
    let reqs = app.on_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE));
    assert_eq!(slots(&reqs), vec![vec![Slot::Overview, Slot::Plan]]);
    let reqs = app.on_key(KeyEvent::new(KeyCode::Char('7'), KeyModifiers::NONE));
    assert_eq!(app.tab, Tab::Efficiency);
    assert_eq!(slots(&reqs), vec![vec![Slot::Efficiency]]);
    let reqs = app.switch_tab(Tab::Machines);
    assert_eq!(slots(&reqs), vec![vec![Slot::Machines]]);
    let reqs = app.on_key(KeyEvent::new(KeyCode::Char('8'), KeyModifiers::NONE));
    assert_eq!(slots(&reqs), vec![vec![Slot::Compute]]);
    app.on_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
    app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(app.tab, Tab::Projects);
    app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    assert_eq!(app.tab, Tab::Compute, "wraps around");
    app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(app.tab, Tab::Overview);
    let reqs = app.on_key(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::NONE));
    assert!(reqs[0].rescan, "manual refresh rescans");
    assert!(app.scanning, "the header says syncing");
}

/// Once loaded, every tab was preloaded: switching sends nothing.
#[test]
fn switching_tabs_after_load_sends_no_request() {
    let (mut app, _fake) = loaded();
    for c in ['2', '3', '4', '5', '6', '7', '8', '1'] {
        let reqs = app.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        assert!(reqs.is_empty(), "tab {c} asked for {:?}", slots(&reqs));
    }
    assert!(app.projects.data.is_some() && app.machines.is_some());
    assert!(app.efficiency.data.is_some() && app.explore.data.is_some());
    // A new question for the view loads it; asking it again does not.
    let reqs = app.on_key(KeyEvent::new(KeyCode::Char('6'), KeyModifiers::NONE));
    assert!(reqs.is_empty());
    let reqs = app.on_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE));
    assert_eq!(slots(&reqs), vec![vec![Slot::Explore]]);
}

/// A scan landing (or a live event) makes every tab stale: the current
/// one reloads in the foreground, the rest in one background request.
#[test]
fn a_scan_reloads_the_tab_and_preloads_the_rest() {
    let (mut app, fake) = loaded();
    ch(&mut app, &fake, '3');
    let reqs = app.refresh(true);
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].rescan && reqs[0].jobs.is_empty(), "the scan first");
    let reqs = app.apply(Reply {
        slot: Slot::Scan,
        generation: 0,
        result: Ok(Payload::Scanned(1)),
    });
    assert!(!app.scanning);
    assert_eq!(reqs.len(), 2);
    assert!(!reqs[0].background && !reqs[0].rescan);
    assert_eq!(
        slots(&reqs[..1]),
        vec![vec![Slot::Header, Slot::Projects, Slot::Alerts]]
    );
    assert!(reqs[1].background);
    let bg: BTreeSet<Slot> = slots(&reqs[1..]).concat().into_iter().collect();
    for s in [
        Slot::Overview,
        Slot::Plan,
        Slot::Tree,
        Slot::Models,
        Slot::Machines,
        Slot::Compute,
        Slot::Explore,
        Slot::Efficiency,
    ] {
        assert!(bg.contains(&s), "{s:?} preloaded");
    }
    assert!(
        !bg.contains(&Slot::Projects),
        "the current tab is foreground"
    );
    // Not yet answered: switching promotes the queued job to the
    // foreground instead of waiting behind the other preloads.
    let reqs = app.switch_tab(Tab::Models);
    assert_eq!(slots(&reqs), vec![vec![Slot::Models]]);
    assert!(!reqs[0].background);
    // A live event does the same without a scan.
    pump(&mut app, &fake, reqs);
    let reqs = app.data_changed();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[1].background);
}

/// A range change asks the new question everywhere without a sync;
/// allocation states don't depend on the range.
#[test]
fn range_change_reloads_without_a_scan() {
    let (mut app, _fake) = loaded();
    let reqs = app.on_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
    assert!(reqs.iter().all(|r| !r.rescan));
    assert_eq!(
        slots(&reqs[..1]),
        vec![vec![Slot::Header, Slot::Overview, Slot::Plan]]
    );
    assert!(reqs[1].background);
}

/// `R` also asks the background loop (peer pulls, meter polls) for a
/// pass; the timer does not.
#[test]
fn manual_refresh_triggers_a_background_sync() {
    let (mut app, _fake) = loaded();
    let n = Arc::new(AtomicUsize::new(0));
    let m = n.clone();
    app.sync_now = Some(Box::new(move || {
        m.fetch_add(1, Ordering::SeqCst);
    }));
    app.refresh(true);
    assert_eq!(n.load(Ordering::SeqCst), 0, "not on the timer");
    app.scanning = false;
    app.on_key(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::NONE));
    assert_eq!(n.load(Ordering::SeqCst), 1);
}

/// A failed job is asked again on the next visit.
#[test]
fn failed_jobs_are_retried_on_the_next_visit() {
    let (mut app, _fake) = loaded();
    let reqs = app.switch_tab(Tab::Projects);
    assert!(reqs.is_empty());
    app.on_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
    let reqs = app.switch_tab(Tab::Overview);
    let (g, job) = reqs[0].jobs[0].clone();
    app.apply(Reply {
        slot: job.slot(),
        generation: g,
        result: Err("database is locked".into()),
    });
    app.switch_tab(Tab::Machines);
    let reqs = app.switch_tab(Tab::Overview);
    assert!(slots(&reqs).concat().contains(&Slot::Overview));
}

#[test]
fn range_cycles() {
    let mut app = App::new(false);
    assert_eq!(app.range, Range::Week);
    let mut seen = vec![];
    for _ in 0..4 {
        app.on_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
        seen.push(app.range.label());
    }
    assert_eq!(seen, ["30d", "all", "24h", "7d"]);
}

#[test]
fn quit_keys() {
    let mut app = App::new(false);
    app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(app.quit);
    let mut app = App::new(false);
    app.on_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
    assert!(app.quit);
}

#[test]
fn tree_expand_collapse_and_explore() {
    let (mut app, fake) = loaded();
    ch(&mut app, &fake, '2');
    let keys = |app: &App| -> Vec<usize> { app.tree.rows.iter().map(|r| r.depth).collect() };
    // Accounts open: claude, alpha, codex, beta.
    assert_eq!(keys(&app), vec![0, 1, 0, 1]);
    ch(&mut app, &fake, 'j'); // alpha
    key(&mut app, &fake, KeyCode::Enter); // open alpha
    assert_eq!(keys(&app), vec![0, 1, 2, 0, 1]);
    key(&mut app, &fake, KeyCode::Right); // already open: step into the session
    assert_eq!(app.tree.state.selected(), Some(2));
    key(&mut app, &fake, KeyCode::Right); // open the session (subagent)
    assert_eq!(keys(&app), vec![0, 1, 2, 3, 0, 1]);
    key(&mut app, &fake, KeyCode::Left); // close the session
    assert_eq!(keys(&app), vec![0, 1, 2, 0, 1]);
    key(&mut app, &fake, KeyCode::Left); // closed already: go to parent
    assert_eq!(app.tree.state.selected(), Some(1));
    key(&mut app, &fake, KeyCode::Left); // close alpha
    assert_eq!(keys(&app), vec![0, 1, 0, 1]);
    ch(&mut app, &fake, 'e');
    assert_eq!(app.tree.rows.len(), 6);
    ch(&mut app, &fake, 'c');
    assert_eq!(keys(&app), vec![0, 0]);

    // Selection survives a refresh.
    ch(&mut app, &fake, 'e');
    ch(&mut app, &fake, 'G');
    let before = app.tree.selected_row().map(|r| r.key.clone());
    ch(&mut app, &fake, 'R');
    assert_eq!(app.tree.selected_row().map(|r| r.key.clone()), before);

    // f on a project: Explore filtered by its account and the project.
    ch(&mut app, &fake, 'g');
    ch(&mut app, &fake, 'j');
    ch(&mut app, &fake, 'f');
    assert_eq!(app.tab, Tab::Explore);
    assert_eq!(
        app.explore.filters,
        vec![
            NodeId::Account {
                provider: Provider::Claude,
                account_id: "acct-a".into()
            },
            NodeId::Project(ALPHA.into())
        ]
    );
    assert_eq!(app.explore.group_by, vec![Dim::Session]);
    let rows = app.explore.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].key[&Dim::Session], "s-alpha-1");
}

#[test]
fn exploring_a_session_from_the_tree_preserves_its_account() {
    let (mut app, fake) = loaded();
    ch(&mut app, &fake, '2');
    ch(&mut app, &fake, 'e');
    ch(&mut app, &fake, 'j');
    ch(&mut app, &fake, 'j');
    ch(&mut app, &fake, 'f');
    assert_eq!(
        app.explore.filters,
        vec![
            "acct:claude:acct-a".parse().unwrap(),
            "sess:claude:s-alpha-1".parse().unwrap()
        ]
    );
    assert_eq!(app.explore.group_by, vec![Dim::Model]);
}

#[test]
fn explore_toggles_drill_and_filters() {
    let (mut app, fake) = loaded();
    ch(&mut app, &fake, '6');
    assert_eq!(app.explore.group_by, vec![Dim::Provider, Dim::Model]);
    assert_eq!(app.explore.rows().len(), 2);

    // Toggle dimensions and the bucket.
    ch(&mut app, &fake, 'd'); // model off
    assert_eq!(app.explore.group_by, vec![Dim::Provider]);
    ch(&mut app, &fake, 'm'); // machine on
    assert_eq!(app.explore.group_by, vec![Dim::Provider, Dim::Machine]);
    ch(&mut app, &fake, 'p'); // provider off
    ch(&mut app, &fake, 'm'); // machine off
    assert!(app.explore.group_by.is_empty());
    assert_eq!(app.explore.rows().len(), 1, "one total row");
    ch(&mut app, &fake, 's'); // session: provider is grouped too, hidden
    let q = app.explore.query(None, 0);
    assert_eq!(q.group_by, vec![Dim::Session, Dim::Provider]);
    assert_eq!(app.explore.group_by, vec![Dim::Session]);
    ch(&mut app, &fake, 't');
    assert_eq!(app.explore.bucket, Some(Bucket::Hour));
    for _ in 0..3 {
        ch(&mut app, &fake, 't');
    }
    assert_eq!(app.explore.bucket, None);

    // Drill into a session row: provider comes from the hidden column.
    key(&mut app, &fake, KeyCode::Enter);
    assert_eq!(
        app.explore.filters,
        vec![NodeId::Session {
            provider: Provider::Claude,
            session_id: "s-alpha-1".into()
        }]
    );
    assert_eq!(app.explore.group_by, vec![Dim::Model]);
    assert_eq!(app.explore.rows()[0].key[&Dim::Model], "claude-opus-5-5");

    // Type a filter.
    ch(&mut app, &fake, '/');
    for c in "machine:testbox".chars() {
        ch(&mut app, &fake, c);
    }
    key(&mut app, &fake, KeyCode::Enter);
    assert_eq!(app.explore.filters.len(), 2);
    assert_eq!(app.explore.filters[1], NodeId::Machine("testbox".into()));
    // A bad one is an error, not a filter.
    ch(&mut app, &fake, '/');
    for c in "nonsense".chars() {
        ch(&mut app, &fake, c);
    }
    key(&mut app, &fake, KeyCode::Enter);
    assert_eq!(app.explore.filters.len(), 2);
    assert!(app.message.as_ref().is_some_and(|m| m.error));
    // Esc cancels typing; keys typed there don't toggle anything.
    ch(&mut app, &fake, '/');
    ch(&mut app, &fake, 'p');
    key(&mut app, &fake, KeyCode::Esc);
    assert!(app.explore.picker.is_none());
    assert_eq!(app.explore.group_by, vec![Dim::Model]);

    // x removes the last filter, X all of them.
    ch(&mut app, &fake, 'x');
    assert_eq!(app.explore.filters.len(), 1);
    ch(&mut app, &fake, 'X');
    assert!(app.explore.filters.is_empty());
    assert_eq!(app.explore.rows().len(), 2, "both models again");

    // Branch rows can't become filters.
    ch(&mut app, &fake, 'd');
    ch(&mut app, &fake, 'b');
    key(&mut app, &fake, KeyCode::Enter);
    assert!(app.explore.filters.is_empty());
    assert!(app.message.as_ref().is_some_and(|m| m.error));
}

#[test]
fn efficiency_grouping_cycles_and_enter_explores() {
    let (mut app, fake) = loaded();
    ch(&mut app, &fake, '7');
    assert_eq!(app.efficiency.group, Dim::Project);
    let keys = |app: &App, d: Dim| -> Vec<String> {
        app.efficiency
            .rows()
            .iter()
            .map(|r| r.key[&d].clone())
            .collect()
    };
    assert_eq!(keys(&app, Dim::Project), vec![ALPHA, BETA]);

    // → and ← cycle project → machine → account → session → branch → provider.
    key(&mut app, &fake, KeyCode::Right);
    assert_eq!(app.efficiency.group, Dim::Machine);
    assert_eq!(keys(&app, Dim::Machine), vec!["testbox", "laptop"]);
    ch(&mut app, &fake, 'l');
    assert_eq!(app.efficiency.group, Dim::Account);
    // Accounts are grouped with their provider (hidden).
    assert_eq!(
        app.efficiency.query(None).group_by,
        vec![Dim::Account, Dim::Provider]
    );
    assert_has(&render(&mut app, 120, 30), "claude Max (acct-a)");
    key(&mut app, &fake, KeyCode::Left);
    key(&mut app, &fake, KeyCode::Left);
    assert_eq!(app.efficiency.group, Dim::Project);
    key(&mut app, &fake, KeyCode::Left);
    assert_eq!(app.efficiency.group, Dim::Provider, "wraps around");

    // Letters pick a grouping directly, as in Explore; sessions show titles.
    ch(&mut app, &fake, 's');
    assert_eq!(app.efficiency.group, Dim::Session);
    assert_has(&render(&mut app, 120, 30), "Refactor parser");
    ch(&mut app, &fake, 'b');
    assert_eq!(app.efficiency.group, Dim::Branch);
    assert_eq!(keys(&app, Dim::Branch), vec!["main"]);
    // Branches have no node id: nothing to explore.
    key(&mut app, &fake, KeyCode::Enter);
    assert_eq!(app.tab, Tab::Efficiency);
    assert!(app.message.as_ref().is_some_and(|m| m.error));

    // The range applies.
    ch(&mut app, &fake, 'o');
    ch(&mut app, &fake, 'r'); // 30d: the old estimated event joins alpha
    assert_eq!(app.efficiency.rows()[0].requests, 3);

    // ⏎ explores the selected project by session.
    ch(&mut app, &fake, 'j');
    key(&mut app, &fake, KeyCode::Enter);
    assert_eq!(app.tab, Tab::Explore);
    assert_eq!(app.explore.filters, vec![NodeId::Project(BETA.into())]);
    assert_eq!(app.explore.group_by, vec![Dim::Session]);
}

/// The fake's events plus claude-opus-5-5 run through Antigravity, so
/// one model spans two providers.
fn loaded_with_shared_model() -> (App, Fake) {
    let mut fake = Fake::new();
    fake.events.push(Ev {
        provider: Provider::Antigravity,
        account: "unknown",
        machine: "laptop",
        project: BETA,
        session: "s-agy-1",
        model: "claude-opus-5-5",
        branch: "main",
        pane: "",
        tag: "",
        ts: fake.now - Duration::hours(5),
        cost: 50.0,
        estimated: false,
    });
    let mut app = App::new(false);
    let first = app.startup();
    pump(&mut app, &fake, first);
    (app, fake)
}

#[test]
fn models_render_with_providers() {
    let (mut app, fake) = loaded_with_shared_model();
    ch(&mut app, &fake, '4');
    assert_eq!(app.tab, Tab::Models);
    for (w, h) in SIZES {
        let s = render(&mut app, w, h);
        assert_has(&s, "Models");
        assert_has(&s, "claude-opus-5-5");
        assert_has(&s, "2 providers");
        assert_has(&s, "● antigravity");
        assert_has(&s, "● codex");
        assert_has(&s, "$1,251");
        assert_has(&s, "$34.06");
        // Out of the 7-day range.
        assert!(!s.contains("claude-haiku-5-5"), "{s}");
    }
    let s = render(&mut app, 160, 40);
    assert_has(&s, "requests");
    assert_has(&s, "share");
    // The model's line, then its providers (most expensive first), then
    // the next model.
    let names: Vec<&str> = s
        .lines()
        .filter_map(|l| {
            [
                "claude-opus-5-5",
                "● claude",
                "● antigravity",
                "gpt-6.2-sol",
            ]
            .into_iter()
            .find(|n| l.contains(n))
        })
        .collect();
    assert_eq!(
        names,
        vec![
            "claude-opus-5-5",
            "● claude",
            "● antigravity",
            "gpt-6.2-sol"
        ]
    );
}

#[test]
fn models_enter_explores_the_line() {
    let (mut app, fake) = loaded_with_shared_model();
    ch(&mut app, &fake, '4');
    let model = || NodeId::Model("claude-opus-5-5".into());
    // The model's own line: every provider.
    key(&mut app, &fake, KeyCode::Enter);
    assert_eq!(app.tab, Tab::Explore);
    assert_eq!(app.explore.filters, vec![model()]);
    assert_eq!(app.explore.group_by, vec![Dim::Project]);
    assert_eq!(
        app.explore.rows().len(),
        2,
        "alpha via claude, beta via agy"
    );
    // Its Antigravity line: that provider only.
    ch(&mut app, &fake, '4');
    ch(&mut app, &fake, 'j');
    ch(&mut app, &fake, 'j');
    key(&mut app, &fake, KeyCode::Enter);
    assert_eq!(
        app.explore.filters,
        vec![NodeId::Provider(Provider::Antigravity), model()]
    );
    assert_eq!(app.explore.rows()[0].key[&Dim::Project], BETA);
    // A model with one provider names it too.
    ch(&mut app, &fake, '4');
    ch(&mut app, &fake, 'G');
    key(&mut app, &fake, KeyCode::Enter);
    assert_eq!(
        app.explore.filters,
        vec![
            NodeId::Provider(Provider::Codex),
            NodeId::Model("gpt-6.2-sol".into())
        ]
    );
}

#[test]
fn projects_enter_explores_by_session() {
    let (mut app, fake) = loaded();
    ch(&mut app, &fake, '3');
    ch(&mut app, &fake, 'j');
    key(&mut app, &fake, KeyCode::Enter);
    assert_eq!(app.tab, Tab::Explore);
    assert_eq!(app.explore.filters, vec![NodeId::Project(BETA.into())]);
    assert_eq!(app.explore.group_by, vec![Dim::Session]);
    assert_eq!(app.explore.rows()[0].key[&Dim::Session], "s-beta-1");
}

/// One Sessions tab: the tree by default, `v` flips to the flat list and
/// back, each loading its own data and keeping its own keys.
#[test]
fn flat_sessions_show_provider_project_machine_then_title() {
    let (mut app, fake) = loaded();
    ch(&mut app, &fake, '2');
    ch(&mut app, &fake, 'v');
    let s = render(&mut app, 140, 30);
    // Two providers and two machines in the list: both columns, in the
    // order every session list uses.
    let hdr = s.lines().find(|l| l.contains("provider")).expect("header");
    let at = |w: &str| hdr.find(w).unwrap_or_else(|| panic!("{w} in {hdr}"));
    assert!(at("last") < at("provider"));
    assert!(at("provider") < at("project"));
    assert!(at("project") < at("machine"));
    assert!(at("machine") < at("session"));
    assert_has(&s, "claude    alpha    testbox  Refactor parser");
}

#[test]
fn sessions_tab_switches_between_tree_and_flat() {
    let (mut app, fake) = loaded();
    ch(&mut app, &fake, '2');
    assert_eq!(app.tab, Tab::Sessions);
    assert!(!app.sessions.flat, "tree first");
    assert!(app.tree.root.is_some());
    for (w, h) in SIZES {
        let s = render(&mut app, w, h);
        assert_has(&s, "VIEW");
        assert_has(&s, "v flat");
        assert_has(&s, "plan");
    }
    ch(&mut app, &fake, 'v');
    assert!(app.sessions.flat);
    assert_eq!(app.sessions.list.as_ref().map(Vec::len), Some(2));
    for (w, h) in SIZES {
        let s = render(&mut app, w, h);
        assert_has(&s, "Refactor parser");
        assert_has(&s, "v tree");
    }
    // Flat keys: ⏎ opens details; `a` (allocate) belongs to the tree.
    key(&mut app, &fake, KeyCode::Enter);
    assert!(app.sessions.detail.is_some());
    ch(&mut app, &fake, 'a');
    assert!(app.tree.edit.is_none());
    // Back to the tree: details close, tree keys work again.
    ch(&mut app, &fake, 'v');
    assert!(!app.sessions.flat);
    assert!(app.sessions.detail.is_none());
    ch(&mut app, &fake, 'a');
    assert!(app.tree.edit.is_some());
    // The view survives leaving the tab.
    key(&mut app, &fake, KeyCode::Esc);
    ch(&mut app, &fake, 'v');
    ch(&mut app, &fake, '1');
    ch(&mut app, &fake, '2');
    assert!(app.sessions.flat);
}

#[test]
fn sessions_live_toggle_and_detail_follow() {
    let (mut app, fake) = loaded();
    flat(&mut app, &fake);
    assert_eq!(app.sessions.list.as_ref().map(Vec::len), Some(2));
    key(&mut app, &fake, KeyCode::Enter);
    let d = app.sessions.detail.as_ref().expect("detail open");
    assert_eq!(d.id, "s-alpha-1");
    assert_eq!(d.data.as_ref().map(|d| d.children.len()), Some(1));
    ch(&mut app, &fake, 'j'); // detail follows the selection
    assert_eq!(
        app.sessions.detail.as_ref().map(|d| d.id.as_str()),
        Some("s-beta-1")
    );
    key(&mut app, &fake, KeyCode::Esc);
    assert!(app.sessions.detail.is_none());
    ch(&mut app, &fake, 'l');
    assert!(app.sessions.live);
    assert_eq!(app.sessions.list.as_ref().map(Vec::len), Some(1));
}

#[test]
fn stale_replies_are_dropped() {
    let fake = Fake::new();
    let mut app = App::new(false);
    let old = app.data_changed().remove(0);
    let new = app.data_changed().remove(0);
    // Reply to the old tab job after a newer one was issued.
    let (g, job) = old.jobs[1].clone();
    app.apply(Reply {
        slot: job.slot(),
        generation: g,
        result: worker::execute(&fake, &job),
    });
    assert!(app.overview.is_none(), "stale reply ignored");
    assert!(app.is_pending(Slot::Overview));
    let (g, job) = new.jobs[1].clone();
    app.apply(Reply {
        slot: job.slot(),
        generation: g,
        result: worker::execute(&fake, &job),
    });
    assert!(app.overview.is_some());
    assert!(!app.is_pending(Slot::Overview));
}

#[test]
fn startup_follows_up_with_one_rescan() {
    let fake = Fake::new();
    let mut app = App::new(false);
    let mut first = app.startup();
    assert_eq!(first.len(), 1, "no preload before the scan");
    let first = first.remove(0);
    assert!(!first.rescan, "stored data shows first");
    let mut follow = Vec::new();
    for (g, job) in first.jobs {
        follow.extend(app.apply(Reply {
            slot: job.slot(),
            generation: g,
            result: worker::execute(&fake, &job),
        }));
    }
    assert_eq!(follow.len(), 1);
    assert!(follow[0].rescan);
}

#[test]
fn api_errors_go_to_the_status_line() {
    let mut app = App::new(false);
    let r = app.data_changed().remove(0);
    let (g, job) = r.jobs[0].clone();
    app.apply(Reply {
        slot: job.slot(),
        generation: g,
        result: Err("database is locked".into()),
    });
    let m = app.message.as_ref().expect("message");
    assert!(m.error);
    assert_eq!(m.text, "database is locked");
    render(&mut app, 80, 24);
}

#[test]
fn coalesce_keeps_newest_job_per_slot() {
    let a = Request {
        background: false,
        rescan: false,
        jobs: vec![
            (1, Job::Tree { from: None }),
            (2, Job::Machines { from: None }),
        ],
    };
    let b = Request {
        background: false,
        rescan: true,
        jobs: vec![(3, Job::Tree { from: None })],
    };
    let (rescan, jobs) = worker::coalesce([a, b]);
    assert!(rescan);
    let gens: Vec<(Slot, u64)> = jobs.iter().map(|(s, g, _)| (*s, *g)).collect();
    assert_eq!(gens, vec![(Slot::Tree, 3), (Slot::Machines, 2)]);
}

#[test]
fn worker_runs_hook_once_and_survives_panics() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let hook: RefreshHook = Box::new(move || {
        let n = c.fetch_add(1, Ordering::SeqCst);
        if n == 1 {
            panic!("scan exploded");
        }
        Ok(0)
    });
    let (req_tx, req_rx) = mpsc::channel();
    let (rep_tx, rep_rx) = mpsc::channel();
    // Queue everything before the worker starts so it coalesces.
    for g in 1..=3 {
        req_tx
            .send(Request {
                background: false,
                rescan: true,
                jobs: vec![(g, Job::Machines { from: None })],
            })
            .expect("send");
    }
    let t = std::thread::Builder::new()
        .name(worker::THREAD_NAME.into())
        .spawn(move || worker::serve(Box::new(Fake::new()), Some(hook), req_rx, rep_tx))
        .expect("spawn");
    let scan = rep_rx.recv().expect("scan reply");
    assert_eq!(scan.slot, Slot::Scan);
    assert!(scan.result.is_ok());
    let r = rep_rx.recv().expect("machines reply");
    assert_eq!((r.slot, r.generation), (Slot::Machines, 3));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "hook ran once for 3 requests"
    );

    // A panicking hook becomes an error reply; the worker keeps serving.
    req_tx
        .send(Request {
            background: false,
            rescan: true,
            jobs: vec![(4, Job::Machines { from: None })],
        })
        .expect("send");
    let scan = rep_rx.recv().expect("scan reply");
    assert!(
        scan.result
            .as_ref()
            .is_err_and(|e| e.contains("scan exploded"))
    );
    let r = rep_rx.recv().expect("reply after panic");
    assert!(r.result.is_ok());
    drop(req_tx);
    t.join().expect("worker exits when the UI goes away");
}

#[test]
fn fill_buckets_adds_empty_days_split_by_provider() {
    let now = Utc::now();
    let row = |ago: i64, p: Provider, cost: f64| UsageRow {
        key: BTreeMap::from([(Dim::Provider, p.to_string())]),
        bucket_start: Some(
            DateTime::from_timestamp((now - Duration::days(ago)).timestamp() / 86_400 * 86_400, 0)
                .expect("ts"),
        ),
        tokens: TokenCounts {
            output: 100,
            ..Default::default()
        },
        cost: Cost {
            output: cost,
            ..Default::default()
        },
        ..empty_row()
    };
    let series = ui::fill_buckets(
        &[
            row(5, Provider::Claude, 1.0),
            row(1, Provider::Claude, 2.0),
            row(1, Provider::Codex, 0.5),
        ],
        Some(now - Duration::days(7)),
        now,
        Bucket::Day,
        0,
    );
    assert_eq!(series.len(), 8, "7 days back through today");
    let used = |b: &ui::Bar| b.1.iter().any(|p| p.1 > 0);
    assert_eq!(series.iter().filter(|b| used(b)).count(), 2);
    assert!(!used(series.last().expect("today")));
    // One part per provider, in order; a day with two providers splits.
    let day = &series[series.len() - 2];
    assert_eq!(
        day.1,
        vec![
            (Provider::Claude, 100, 2.0),
            (Provider::Codex, 100, 0.5),
            (Provider::Antigravity, 0, 0.0)
        ]
    );
}

#[test]
fn remote_mode_never_rescans() {
    let mut app = App::new(true);
    app.can_rescan = false;
    let reqs = app.refresh(true);
    assert!(reqs.iter().all(|r| !r.rescan));
    assert_eq!(
        slots(&reqs[..1]),
        vec![vec![Slot::Header, Slot::Overview, Slot::Plan, Slot::Alerts]]
    );
    assert!(!app.scanning, "no scan indicator without a refresh hook");
}

// ------------------------------------------------------------ allocation editing

fn codex_acct() -> NodeId {
    NodeId::Account {
        provider: Provider::Codex,
        account_id: "acct-b".into(),
    }
}

/// The Tree tab with row `row` selected (0 claude, 1 alpha, 2 codex, 3 beta).
fn tree_at(row: usize) -> (App, Fake) {
    let (mut app, fake) = loaded();
    ch(&mut app, &fake, '2');
    for _ in 0..row {
        ch(&mut app, &fake, 'j');
    }
    (app, fake)
}

fn typed(app: &mut App, api: &dyn TractiApi, text: &str) {
    for c in text.chars() {
        ch(app, api, c);
    }
}

fn form(app: &App) -> &crate::app::AllocForm {
    match &app.tree.edit {
        Some(TreeEdit::Form(f)) => f,
        other => panic!("expected the allocation form, got {other:?}"),
    }
}

fn last_message(app: &App) -> (String, bool) {
    let m = app.message.as_ref().expect("a message");
    (m.text.clone(), m.error)
}

#[test]
fn alloc_form_puts_and_refreshes() {
    let (mut app, fake) = tree_at(2); // the codex account: no allocations
    ch(&mut app, &fake, 'a');
    let f = form(&app);
    assert_eq!(f.node, codex_acct());
    assert_eq!(f.window, AllocWindow::Weekly, "weekly by default");
    assert_eq!(f.input, "");
    typed(&mut app, &fake, "$50");
    key(&mut app, &fake, KeyCode::Enter);
    assert_eq!(
        fake.puts(),
        vec![AllocationInput {
            node: codex_acct(),
            window: AllocWindow::Weekly,
            limit: Limit::Usd(50.0),
            note: None,
        }]
    );
    assert!(app.tree.edit.is_none(), "a saved form closes");
    let (text, error) = last_message(&app);
    assert!(!error);
    assert_eq!(text, "weekly limit $50 set on codex Plus (acct-b)");
    // Allocation states were reloaded: the panel and marker show it.
    assert!(
        app.allocations_of(&codex_acct())
            .iter()
            .any(|a| a.limit == Limit::Usd(50.0))
    );
    app.message = None;
    let s = render(&mut app, 160, 40);
    assert_has(&s, "ALLOCATIONS  codex Plus (acct-b)");
    assert_has(&s, "weekly");
    assert_has(&s, "$50.00");
    assert_has(&s, "wk 2469%"); // the fake bills accounts $1,234.56

    // A bare number is USD too; percent works on plan windows.
    ch(&mut app, &fake, 'a');
    assert_eq!(form(&app).input, "$50", "prefilled with the current limit");
    key(&mut app, &fake, KeyCode::Backspace);
    key(&mut app, &fake, KeyCode::Backspace);
    key(&mut app, &fake, KeyCode::Backspace);
    typed(&mut app, &fake, "20%");
    key(&mut app, &fake, KeyCode::Enter);
    assert_eq!(fake.puts()[1].limit, Limit::Percent(20.0));
    ch(&mut app, &fake, 'a');
    key(&mut app, &fake, KeyCode::Tab); // day
    typed(&mut app, &fake, "75");
    key(&mut app, &fake, KeyCode::Enter);
    assert_eq!(fake.puts()[2].window, AllocWindow::Day);
    assert_eq!(fake.puts()[2].limit, Limit::Usd(75.0));
}

#[test]
fn a_refresh_cannot_retarget_a_terminal_edit_or_confirm_a_changed_limit() {
    let (mut app, fake) = tree_at(1);
    ch(&mut app, &fake, 'a');
    typed(&mut app, &fake, "5");
    // The selected project drops out while the editor owns the keyboard.
    let mut root = app.tree.root.clone().unwrap();
    root.children.remove(0);
    app.tree.set_root(root);
    key(&mut app, &fake, KeyCode::Enter);
    assert!(fake.puts().is_empty());
    assert_has(&render(&mut app, 80, 24), "esc discard");
    key(&mut app, &fake, KeyCode::Esc);
    assert!(app.tree.edit.is_none());

    let (mut app, fake) = tree_at(3);
    ch(&mut app, &fake, 'x');
    let changed = app
        .alerts
        .as_mut()
        .unwrap()
        .allocations
        .iter_mut()
        .find(|a| a.node == NodeId::Project(BETA.into()))
        .unwrap();
    changed.limit = Limit::Usd(99.);
    ch(&mut app, &fake, 'y');
    assert!(fake.deletes().is_empty());
    assert_has(&render(&mut app, 80, 24), "esc discard");
    key(&mut app, &fake, KeyCode::Esc);
    assert!(app.tree.edit.is_none());
}

#[test]
fn alloc_form_window_cycles_and_prefills() {
    let (mut app, fake) = tree_at(1); // alpha: weekly $1000
    ch(&mut app, &fake, 'a');
    assert_eq!(form(&app).window, AllocWindow::Weekly);
    assert_eq!(form(&app).input, "$1000");
    let mut seen = vec![];
    for _ in 0..4 {
        key(&mut app, &fake, KeyCode::Tab);
        seen.push((form(&app).window, form(&app).input.clone()));
    }
    assert_eq!(
        seen,
        vec![
            (AllocWindow::Day, String::new()),
            (AllocWindow::Month, String::new()),
            (AllocWindow::FiveHour, String::new()),
            (AllocWindow::Weekly, "$1000".into()),
        ]
    );
    key(&mut app, &fake, KeyCode::Left);
    assert_eq!(form(&app).window, AllocWindow::FiveHour);
    key(&mut app, &fake, KeyCode::Right);
    key(&mut app, &fake, KeyCode::BackTab);
    assert_eq!(form(&app).window, AllocWindow::FiveHour);
    // Typed text stays when the window changes.
    typed(&mut app, &fake, "10%");
    key(&mut app, &fake, KeyCode::Tab);
    assert_eq!(form(&app).window, AllocWindow::Weekly);
    assert_eq!(form(&app).input, "10%");
    assert_eq!(
        app.tab,
        Tab::Sessions,
        "Tab cycles the window, not the view"
    );
    assert!(fake.puts().is_empty());

    // The form and its hints render, narrow and wide.
    for (w, h) in SIZES {
        let s = render(&mut app, w, h);
        assert_has(&s, "SET ALLOCATION  project:alpha");
        assert_has(&s, "five_hour");
        assert_has(&s, "› 10%");
        assert_has(&s, "esc cancel");
    }
}

#[test]
fn alloc_form_rejects_invalid_input() {
    let (mut app, fake) = tree_at(2);
    ch(&mut app, &fake, 'a');
    for bad in ["abc", "-5", "120%", ""] {
        let f = form(&app).clone();
        for _ in 0..f.input.chars().count() {
            key(&mut app, &fake, KeyCode::Backspace);
        }
        typed(&mut app, &fake, bad);
        key(&mut app, &fake, KeyCode::Enter);
        let (_, error) = last_message(&app);
        assert!(error, "{bad:?} accepted");
        assert!(app.tree.edit.is_some(), "the form stays open");
    }
    // Percent only on plan windows.
    key(&mut app, &fake, KeyCode::Tab); // day
    typed(&mut app, &fake, "20%");
    key(&mut app, &fake, KeyCode::Enter);
    let (text, error) = last_message(&app);
    assert!(error);
    assert!(text.contains("five_hour or weekly"), "{text}");
    assert!(fake.puts().is_empty(), "nothing was sent");
    assert_has(&render(&mut app, 80, 24), "▲ a percent limit");
}

#[test]
fn alloc_form_esc_cancels_and_keys_stay_in_the_form() {
    let (mut app, fake) = tree_at(2);
    ch(&mut app, &fake, 'a');
    // Global keys are text while typing.
    typed(&mut app, &fake, "q?r1x");
    assert!(!app.quit, "q types, it does not quit");
    assert!(!app.show_help);
    assert_eq!(app.tab, Tab::Sessions);
    assert_eq!(app.range, Range::Week);
    assert_eq!(form(&app).input, "q?r1x");
    key(&mut app, &fake, KeyCode::Esc);
    assert!(app.tree.edit.is_none());
    assert!(fake.puts().is_empty());
    // Back to normal keys.
    ch(&mut app, &fake, 'q');
    assert!(app.quit);
}

#[test]
fn alloc_put_error_shows_and_keeps_the_form() {
    let (mut app, fake) = tree_at(2);
    *fake.put_error.lock().unwrap() =
        Some("codex reports no plan usage, so a percent limit cannot be checked".into());
    ch(&mut app, &fake, 'a');
    typed(&mut app, &fake, "20%");
    key(&mut app, &fake, KeyCode::Enter);
    assert_eq!(fake.puts().len(), 1);
    let (text, error) = last_message(&app);
    assert!(error);
    assert_eq!(
        text,
        "codex reports no plan usage, so a percent limit cannot be checked"
    );
    let f = form(&app);
    assert_eq!(f.saving, None, "ready to retry");
    assert_eq!(f.input, "20%");
    assert!(!app.busy());
    // Fixed and saved.
    *fake.put_error.lock().unwrap() = None;
    for _ in 0..3 {
        key(&mut app, &fake, KeyCode::Backspace);
    }
    typed(&mut app, &fake, "$5");
    key(&mut app, &fake, KeyCode::Enter);
    assert!(app.tree.edit.is_none());
    assert!(!last_message(&app).1);
}

#[test]
fn alloc_delete_confirms_or_picks_a_window() {
    // beta has one allocation: a y/n prompt.
    let (mut app, fake) = tree_at(3);
    ch(&mut app, &fake, 'x');
    assert!(matches!(app.tree.edit, Some(TreeEdit::Delete(_))));
    let s = render(&mut app, 80, 24);
    assert_has(&s, "DELETE ALLOCATION  project:beta");
    assert_has(&s, "delete the day limit $40? y/n");
    ch(&mut app, &fake, 'n');
    assert!(app.tree.edit.is_none());
    assert!(fake.deletes().is_empty());
    ch(&mut app, &fake, 'x');
    ch(&mut app, &fake, 'y');
    let beta_day = AllocationKey {
        node: NodeId::Project(BETA.into()),
        window: AllocWindow::Day,
    };
    assert_eq!(fake.deletes(), vec![beta_day]);
    assert!(app.tree.edit.is_none());
    assert_eq!(
        last_message(&app),
        ("day limit removed from project:beta".into(), false)
    );
    assert!(app.allocations_of(&NodeId::Project(BETA.into())).is_empty());
    // Nothing left to delete.
    ch(&mut app, &fake, 'x');
    assert!(app.tree.edit.is_none());
    assert!(last_message(&app).1);

    // alpha gets a second allocation: pick which one goes.
    let (mut app, fake) = tree_at(1);
    ch(&mut app, &fake, 'a');
    key(&mut app, &fake, KeyCode::BackTab); // five_hour
    typed(&mut app, &fake, "20%");
    key(&mut app, &fake, KeyCode::Enter);
    ch(&mut app, &fake, 'x');
    app.message = None; // the save's confirmation would cover the hints
    let s = render(&mut app, 160, 40);
    assert_has(&s, "five_hour 20%");
    assert_has(&s, "weekly $1000");
    assert_has(&s, "tab window");
    key(&mut app, &fake, KeyCode::Tab); // weekly
    key(&mut app, &fake, KeyCode::Esc);
    assert!(fake.deletes().is_empty(), "esc cancels");
    ch(&mut app, &fake, 'x');
    key(&mut app, &fake, KeyCode::Right);
    key(&mut app, &fake, KeyCode::Enter);
    assert_eq!(
        fake.deletes(),
        vec![AllocationKey {
            node: NodeId::Project(ALPHA.into()),
            window: AllocWindow::Weekly,
        }]
    );
    let left: Vec<AllocWindow> = app
        .allocations_of(&NodeId::Project(ALPHA.into()))
        .iter()
        .map(|a| a.window)
        .collect();
    assert_eq!(left, vec![AllocWindow::FiveHour]);
}

#[test]
fn alloc_panel_shows_the_selected_nodes_allocations() {
    let (mut app, _fake) = tree_at(1); // alpha
    for (w, h) in SIZES {
        let s = render(&mut app, w, h);
        assert_has(&s, "ALLOCATIONS  project:alpha");
        assert_has(&s, "weekly");
        assert_has(&s, "$1,201 of $1,000");
        assert_has(&s, "120%");
        assert_has(&s, "over");
        assert_has(&s, "a allocate");
    }
    // No panel on a node without allocations, nor in a short terminal.
    let (mut app, _fake) = tree_at(2);
    assert!(!render(&mut app, 160, 40).contains("ALLOCATIONS"));
    let (mut app, _fake) = tree_at(1);
    assert!(!render(&mut app, 80, 10).contains("ALLOCATIONS"));
    // The help overlay lists the keys.
    app.show_help = true;
    assert_has(&render(&mut app, 160, 50), "allocate $50, 50 or 20%");
}

#[test]
fn alloc_form_works_on_misc_nodes() {
    let (mut app, fake) = tree_at(0);
    let mut root = fake.tree(&TreeQuery::default()).expect("tree");
    let misc = NodeId::Misc {
        scope: String::new(),
        provider: Provider::Claude,
        account_id: "acct-a".into(),
    };
    root.children[0].children.push(TreeNode {
        id: Some(misc.clone()),
        kind: TreeNodeKind::Misc,
        label: "misc".into(),
        tokens: TokenCounts::default(),
        cost: Cost::default(),
        requests: 0,
        last_at: None,
        // An estimate (a misc node without one is not listed).
        plan: Some(tracti_model::PlanShare {
            scope: String::new(),
            incomplete: false,
            window_minutes: 10080,
            used_percent: Some(40.0),
            readings: 3,
            windows: 1,
            measured_from: None,
            measured_to: None,
            local_cost_usd: Some(40.0),
            percent_per_usd: Some(0.5),
            misc_percent: Some(20.0),
            misc_low: None,
            misc_high: None,
            est_cost_usd: Some(40.0),
            confidence: Some(Confidence::High),
        }),
        children: vec![],
    });
    app.tree.set_root(root);
    ch(&mut app, &fake, 'j');
    ch(&mut app, &fake, 'j'); // claude, alpha, misc
    ch(&mut app, &fake, 'a');
    typed(&mut app, &fake, "10%");
    key(&mut app, &fake, KeyCode::Enter);
    assert_eq!(fake.puts()[0].node, misc);
    assert_eq!(fake.puts()[0].window, AllocWindow::Weekly);
}

#[test]
fn coalesce_never_drops_edits() {
    let put = |n: f64| {
        Job::PutAllocation(AllocationInput {
            node: codex_acct(),
            window: AllocWindow::Weekly,
            limit: Limit::Usd(n),
            note: None,
        })
    };
    let a = Request {
        background: false,
        rescan: false,
        jobs: vec![(1, Job::Alerts { tz_offset_secs: 0 }), (2, put(1.0))],
    };
    let b = Request {
        background: false,
        rescan: false,
        jobs: vec![(3, put(2.0)), (4, Job::Alerts { tz_offset_secs: 0 })],
    };
    let (_, jobs) = worker::coalesce([a, b]);
    let gens: Vec<(Slot, u64)> = jobs.iter().map(|(s, g, _)| (*s, *g)).collect();
    assert_eq!(
        gens,
        vec![(Slot::Edit, 2), (Slot::Edit, 3), (Slot::Alerts, 4)],
        "every edit, in order, before the reads"
    );
}

#[test]
fn tree_shows_plan_use_and_misc_estimates() {
    let (mut app, fake) = tree_at(0);
    let mut root = fake.tree(&TreeQuery::default()).expect("tree");
    let share = |used: f64, misc: Option<f64>| tracti_model::PlanShare {
        scope: String::new(),
        incomplete: false,
        window_minutes: 10080,
        used_percent: Some(used),
        readings: 12,
        windows: 1,
        measured_from: None,
        measured_to: None,
        local_cost_usd: Some(40.0),
        percent_per_usd: misc.map(|_| 0.5),
        misc_percent: misc,
        misc_low: misc.map(|m| m - 4.0),
        misc_high: misc.map(|m| m + 5.0),
        est_cost_usd: misc.map(|m| m / 0.5),
        confidence: Some(if misc.is_some() {
            Confidence::High
        } else {
            Confidence::None
        }),
    };
    let misc_node = |acct: &str, plan| TreeNode {
        id: Some(NodeId::Misc {
            scope: String::new(),
            provider: Provider::Claude,
            account_id: acct.into(),
        }),
        kind: TreeNodeKind::Misc,
        label: "misc".into(),
        tokens: TokenCounts::default(),
        cost: Cost::default(),
        requests: 0,
        last_at: None,
        plan: Some(plan),
        children: vec![],
    };
    root.children[0].plan = Some(share(42.0, None));
    root.children[0]
        .children
        .push(misc_node("acct-a", share(42.0, Some(26.0))));
    root.children[1]
        .children
        .push(misc_node("acct-b", share(10.0, None)));
    app.tree.set_root(root);
    let s = render(&mut app, 160, 40);
    assert_has(&s, "42% wk");
    assert_has(&s, "~26% wk");
    assert_has(&s, "≈$52.00");
    // An uncalibrated misc node (no estimate) is left out.
    let misc_rows = s.lines().filter(|l| l.trim_start().starts_with("misc"));
    assert_eq!(misc_rows.count(), 1, "{s}");
}

// ------------------------------------------------------------ tags and panes

#[test]
fn explore_groups_by_tag_and_pane_with_labels() {
    let (mut app, fake) = loaded();
    ch(&mut app, &fake, '6');
    // Replace provider, model with tag.
    ch(&mut app, &fake, 'p');
    ch(&mut app, &fake, 'd');
    ch(&mut app, &fake, 'g');
    assert_eq!(app.explore.group_by, vec![Dim::Tag]);
    let s = render(&mut app, 160, 40);
    assert_has(&s, "team/lane-1");
    assert_has(&s, "(untagged)");
    assert_has(&s, "tags overlap");
    // Pane instead: labels, not block ids.
    ch(&mut app, &fake, 'g');
    ch(&mut app, &fake, 'n');
    assert_eq!(app.explore.group_by, vec![Dim::Pane]);
    let s = render(&mut app, 80, 24);
    assert_has(&s, "cc:refactor");
    assert_has(&s, "block:b2");
    assert!(!s.contains("tags overlap"), "{s}");
    // Drill into the labelled pane: a pane filter, grouped by session.
    key(&mut app, &fake, KeyCode::Enter);
    assert_eq!(app.explore.filters, vec![NodeId::Pane("block:a1".into())]);
    assert_eq!(app.explore.group_by, vec![Dim::Session]);
    let s = render(&mut app, 80, 24);
    assert_has(&s, "pane cc:refactor");
    // A tag typed as a filter.
    ch(&mut app, &fake, 'X');
    ch(&mut app, &fake, '/');
    for c in "tag:team".chars() {
        ch(&mut app, &fake, c);
    }
    key(&mut app, &fake, KeyCode::Enter);
    assert_eq!(app.explore.filters, vec![NodeId::Tag("team".into())]);
    let total = &app.explore.data.as_ref().unwrap().table.total;
    assert!((total.cost.total() - 1200.5).abs() < 1e-6);
}

#[test]
fn session_detail_shows_launches() {
    let (mut app, fake) = loaded();
    flat(&mut app, &fake);
    key(&mut app, &fake, KeyCode::Enter);
    let at = Utc::now() - Duration::days(2);
    let launch = |source: &str, tags: &[&str], label: Option<&str>| tracti_model::SessionLaunch {
        provider: Provider::Claude,
        session_id: "s-alpha-1".into(),
        started_at: at,
        source: Some(source.into()),
        tags: tags.iter().map(|t| t.to_string()).collect(),
        rex_block: Some("block:a1".into()),
        rex_label: label.map(Into::into),
        rex_session: None,
        ancestry: vec!["zsh".into(), "rex".into()],
    };
    let d = app.sessions.detail.as_mut().unwrap().data.as_mut().unwrap();
    d.session.launches = vec![
        launch("startup", &["team/lane-1"], Some("cc:refactor")),
        launch("resume", &[], None),
    ];
    let s = render(&mut app, 160, 40);
    assert_has(&s, "launches");
    assert_has(&s, "startup · team/lane-1 · pane cc:refactor");
    assert_has(&s, "‹ zsh ‹ rex");
    assert_has(&s, "resume · pane block:a1 ‹ zsh ‹ rex");
}

#[test]
fn plan_cards_are_one_per_account() {
    let (mut app, _fake) = loaded();
    // A second Claude login: one with a label from the config, its meters
    // a copy of the first's.
    let plan = app.plan.as_mut().expect("plan");
    let mut second: Vec<WindowForecast> = plan
        .forecasts
        .iter()
        .filter(|f| f.provider == Provider::Claude)
        .cloned()
        .collect();
    for f in &mut second {
        f.account_id = Some("acct-work".into());
        f.used_percent = 12.0;
    }
    plan.forecasts.extend(second);
    for (w, h) in SIZES {
        let s = render(&mut app, w, h);
        // Unlabelled logins of a provider with several are told apart by id.
        assert_has(&s, "claude Max acct-a");
        assert_has(&s, "claude acct-w");
        assert_has(&s, "codex Plus");
        assert!(!s.contains("codex Plus acct"), "single login, no id:\n{s}");
    }
    let header = app.header.as_mut().expect("header");
    header.accounts.push(Account {
        provider: Provider::Claude,
        account_id: "acct-work".into(),
        plan: Some("Pro".into()),
        tier: None,
        label: Some("work".into()),
        machines: vec![],
        source: None,
        plan_history: vec![],
        detected_at: Utc::now(),
    });
    let s = render(&mut app, 160, 40);
    assert_has(&s, "work Pro");
}

#[test]
fn meter_is_a_plain_fill_on_a_track() {
    use crate::ui::theme::Tone;
    use crate::ui::widgets::Meter;
    let text = |used: f64, w: usize| -> String {
        Meter {
            used,
            tone: Tone::Normal,
        }
        .spans(w)
        .iter()
        .map(|s| s.content.as_ref())
        .collect()
    };
    assert_eq!(text(50.0, 20), "━━━━━━━━━━──────────");
    // No pace tick, whatever the share.
    assert!(!text(10.0, 10).contains(['╋', '┼']));
    // Any use shows; none shows nothing.
    assert_eq!(text(1.0, 10), "━─────────");
    assert_eq!(text(0.0, 4), "────");
}

#[test]
fn colors_come_from_the_terminal_palette() {
    use ratatui::style::Color;
    // Named ANSI colors only: the terminal's theme decides what they look
    // like, so nothing is drawn in RGB or 256-color indexes.
    let (mut app, fake) = loaded();
    let check = |app: &mut App, what: &str| {
        let mut term = Terminal::new(TestBackend::new(160, 40)).expect("terminal");
        term.draw(|f| ui::draw(f, app)).expect("draw");
        for cell in term.backend().buffer().content() {
            for c in [cell.fg, cell.bg] {
                assert!(
                    !matches!(c, Color::Rgb(..) | Color::Indexed(_)),
                    "{what}: {c:?} at {:?}",
                    cell.symbol()
                );
            }
        }
    };
    for c in ['1', '2', 'v', '3', '4', '5', '6'] {
        ch(&mut app, &fake, c);
        check(&mut app, &format!("tab {c}"));
    }
    app.show_help = true;
    check(&mut app, "help");
}

#[test]
fn cards_show_idle_windows_early_resets_and_unmetered_usage() {
    let (mut app, fake) = loaded();
    // Default range (7d): both early resets of the Codex weekly window.
    let s = render(&mut app, 160, 40);
    assert_has(&s, "reset early  weekly ×2");
    assert!(!s.contains("+62%"), "{s}");
    // A Claude 5-hour window that has not started (the resets endpoint
    // says so), and Antigravity usage, which has no account or meters.
    let plan = app.plan.as_mut().expect("plan");
    let mut idle = plan.forecasts[0].clone();
    idle.window = WindowKind::FiveHour;
    idle.window_minutes = 300;
    idle.used_percent = 0.0;
    idle.resets_at = None;
    plan.resets.upcoming.push(tracti_model::UpcomingReset {
        provider: idle.provider,
        account_id: idle.account_id.clone(),
        window: idle.window,
        window_minutes: 300,
        scope: String::new(),
        plan: None,
        state: tracti_model::ResetState::NotStarted,
        resets_at: None,
        used_percent: 0.0,
        observed_at: idle.observed_at,
    });
    plan.forecasts.insert(0, idle);
    let o = app.overview.as_mut().expect("overview");
    o.by_account.rows.push(UsageRow {
        key: BTreeMap::from([
            (Dim::Provider, "antigravity".to_string()),
            (Dim::Account, "unknown".to_string()),
        ]),
        cost: Cost {
            input: 12.5,
            ..Default::default()
        },
        ..empty_row()
    });
    for (w, h) in SIZES {
        let s = render(&mut app, w, h);
        // The idle window is left out; the card's others still show.
        assert!(!s.contains("not started"), "{s}");
        assert!(!s.contains("idle"), "{s}");
        assert_has(&s, "antigravity · no plan meters");
        assert_has(&s, "$12.50");
    }
    // A card whose windows are all idle says so once, on its title.
    let plan = app.plan.as_mut().expect("plan");
    let claude: Vec<_> = plan
        .forecasts
        .iter()
        .filter(|f| f.provider == Provider::Claude)
        .cloned()
        .collect();
    plan.resets
        .upcoming
        .retain(|u| u.provider != Provider::Claude);
    for f in claude {
        plan.resets.upcoming.push(tracti_model::UpcomingReset {
            provider: f.provider,
            account_id: f.account_id.clone(),
            window: f.window,
            window_minutes: f.window_minutes,
            scope: f.scope.clone(),
            plan: None,
            state: tracti_model::ResetState::NotStarted,
            resets_at: None,
            used_percent: 0.0,
            observed_at: f.observed_at,
        });
    }
    let s = render(&mut app, 160, 40);
    let title = s
        .lines()
        .find(|l| l.contains("claude"))
        .expect("claude card");
    assert_has(title, "· idle");
    assert_eq!(s.matches("idle").count(), 1, "{s}");
    // The day range (week → month → all → day) leaves out the older reset.
    for _ in 0..3 {
        ch(&mut app, &fake, 'r');
    }
    assert_eq!(app.range, crate::app::Range::Day);
    let s = render(&mut app, 160, 40);
    assert!(
        !s.contains("2×"),
        "range {:?} should hold one reset:\n{s}",
        app.range
    );
    // Machines lists the provider among the accounts.
    ch(&mut app, &fake, '5');
    app.machines.as_mut().expect("machines").unaccounted =
        vec![(Provider::Antigravity, vec!["box1".into()])];
    let s = render(&mut app, 160, 40);
    assert_has(&s, "none on disk");
}

/// Compute Usage has a row per machine with its resources, a row per
/// extra GPU, and a note for a machine whose tracti reports none; columns
/// give way on a narrow terminal; the section reloads on its timer.
#[test]
fn compute_usage_shows_each_machines_resources() {
    let (mut app, fake) = loaded();
    ch(&mut app, &fake, '5');
    assert_eq!(app.tab, Tab::Machines);
    let s = render(&mut app, 200, 40);
    assert_has(&s, "ACCOUNTS");
    assert!(!s.contains("last hour"));
    ch(&mut app, &fake, '8');
    assert_eq!(app.tab, Tab::Compute);
    let s = render(&mut app, 200, 40);
    assert_has(&s, "Compute Usage");
    assert_has(&s, "COMPUTE");
    assert!(!s.contains("ACCOUNTS"));
    let row = s
        .lines()
        .find(|l| l.contains("testbox") && l.contains('%'))
        .expect("testbox row");
    for want in [
        "42%",
        "91°",
        "4.50",
        "21.0/64.0G",
        "97%",
        "11.0/16.0G",
        "66°",
        "50%",
        "2d 5h",
    ] {
        assert_has(row, want);
    }
    // The main GPU is the one with the most memory; the other has its row.
    assert_has(&s, "Radeon");
    assert_has(&s, "no resources from laptop: update tracti there");
    // An hour of CPU: rising bars.
    assert!(row.contains('█') || row.contains('▇'), "{row}");
    // Narrow: the extras go, the essentials stay.
    let s = render(&mut app, 80, 40);
    let row = s
        .lines()
        .find(|l| l.contains("testbox") && l.contains('%'))
        .expect("narrow row");
    for want in ["42%", "97%"] {
        assert_has(row, want);
    }
    assert!(!row.contains("2d 5h"), "{row}");

    // The timer reloads compute only while the tab is shown.
    assert!(app.compute_tick().is_empty(), "the period has not passed");
    app.switch_tab(Tab::Overview);
    assert!(app.compute_tick().is_empty());
}

/// An older server without `GET /v1/system`: the section says so.
#[test]
fn compute_usage_against_an_old_server() {
    let mut fake = Fake::new();
    fake.phase3 = false;
    let mut app = App::new(false);
    let first = app.startup();
    pump(&mut app, &fake, first);
    ch(&mut app, &fake, '8');
    assert!(app.compute.as_ref().is_some_and(|c| c.unsupported));
    let s = render(&mut app, 160, 40);
    assert_has(&s, "too old to report resources");
}

// ------------------------------------------------------------ layout rules

#[test]
fn columns_fill_the_width_and_shrink_widest_first() {
    use crate::ui::widgets::{COL_GAP, Col, fit_cols};
    let total = |ws: &[u16]| ws.iter().sum::<u16>() + (ws.len() as u16 - 1) * COL_GAP;
    // Room to spare: the bar grows to its most, the name takes the rest,
    // so the table spans the width; fixed and text columns keep theirs.
    let cols = [
        Col::fill(10, 6),
        Col::bar(14, 8, 32),
        Col::text(12, 6),
        Col::fixed(9),
    ];
    let ws = fit_cols(100, &cols);
    assert_eq!(ws[1], 32);
    assert_eq!(&ws[2..], &[12, 9]);
    assert_eq!(total(&ws), 100, "{ws:?}");
    // Short of room: the widest gives first, short values stay whole,
    // nothing goes below its least width.
    let cols = [Col::fill(40, 16), Col::text(12, 6), Col::fixed(9)];
    let ws = fit_cols(60, &cols);
    assert_eq!(ws, vec![35, 12, 9]);
    let ws = fit_cols(36, &cols);
    assert_eq!(ws, vec![16, 7, 9], "{ws:?}");
    assert_eq!(fit_cols(10, &cols), vec![16, 6, 9]);
    // No fill column: what is left stays unused.
    assert_eq!(fit_cols(50, &[Col::text(5, 3), Col::fixed(9)]), vec![5, 9]);
}

#[test]
fn key_values_wrap_under_the_value() {
    use crate::ui::widgets::kv_wrapped;
    use ratatui::text::Span;
    let lines = kv_wrapped(
        "tokens",
        10,
        30,
        vec![
            Span::raw("12.0M"),
            Span::raw("  in 2.0K"),
            Span::raw(" · cache 12.0M / 0"),
            Span::raw(" · out 4.0K"),
        ],
    );
    let text: Vec<String> = lines
        .iter()
        .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
        .collect();
    assert_eq!(
        text,
        vec![
            "tokens    12.0M  in 2.0K",
            "          cache 12.0M / 0",
            "          out 4.0K"
        ]
    );
}

/// Every table spans its view: its last column (the usage block's `cost`,
/// the tree's limit) ends at the body's right edge, at any width, in
/// every detailed tab.
#[test]
fn tables_end_at_the_right_edge() {
    let (mut app, fake) = loaded();
    for tab in ['2', 'v', '3', '4', '5', '6', '7'] {
        ch(&mut app, &fake, tab);
        for w in [80u16, 100, 120, 160] {
            // Efficiency puts the selected row's detail beside the table
            // when wide.
            if tab == '7' && w >= 140 {
                continue;
            }
            let s = render(&mut app, w, 36);
            // (The tree's limit column follows cost.)
            let heads: Vec<&str> = s
                .lines()
                .filter(|l| {
                    let t = l.trim_end();
                    t.contains(" tokens ")
                        && (t.ends_with(" cost") || t.ends_with(" cost       limit"))
                })
                .collect();
            assert!(!heads.is_empty(), "tab {tab} at {w}: no header\n{s}");
            for h in heads {
                let end = h.trim_end().chars().count();
                assert_eq!(end, w as usize - 1, "tab {tab} at {w}:\n{s}");
            }
        }
    }
}

/// Past `MAX_WIDTH` the screen is the same layout, centered.
#[test]
fn wide_terminals_center_the_max_width_screen() {
    use crate::ui::MAX_WIDTH;
    let (mut app, fake) = loaded();
    for tab in ['1', '2', '3', '4', '5', '6', '7', '8'] {
        ch(&mut app, &fake, tab);
        let at_max = render(&mut app, MAX_WIDTH, 40);
        let wide = render(&mut app, MAX_WIDTH + 80, 40);
        for (a, b) in at_max.lines().zip(wide.lines()) {
            let b: Vec<char> = b.chars().collect();
            assert!(b[..40].iter().all(|c| *c == ' '), "tab {tab}:\n{wide}");
            assert!(b[40 + MAX_WIDTH as usize..].iter().all(|c| *c == ' '));
            let mid: String = b[40..40 + MAX_WIDTH as usize].iter().collect();
            assert_eq!(mid, a, "tab {tab}");
        }
    }
}

#[test]
fn plan_cards_fill_the_shortest_column_and_stay_whole() {
    let (mut app, _fake) = loaded();
    // A third card (a second Claude login) as tall as the first.
    let plan = app.plan.as_mut().expect("plan");
    let mut second: Vec<WindowForecast> = plan
        .forecasts
        .iter()
        .filter(|f| f.provider == Provider::Claude)
        .cloned()
        .collect();
    for f in &mut second {
        f.account_id = Some("acct-work".into());
    }
    plan.forecasts.extend(second);
    // Two columns: the third card goes under the shorter first card, not
    // into a new row below the taller second.
    let s = render(&mut app, 160, 40);
    let lines: Vec<&str> = s.lines().collect();
    let at = |needle: &str| {
        lines
            .iter()
            .position(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?}:\n{s}"))
    };
    let third = at("claude acct-w");
    assert_eq!(lines[third].find("claude acct-w"), Some(1), "{s}");
    assert_eq!(third, at("reset early") + 1, "{s}");
    // Short: the blank lines between cards go first, then whole cards,
    // counted on the label; never a card's title without its meters.
    let s = render(&mut app, 160, 14);
    assert_has(&s, "PLANS  … 1 more");
    assert!(!s.contains("claude acct-w"), "{s}");
    let s = render(&mut app, 80, 24);
    assert_has(&s, "claude acct-w");
    let title = s
        .lines()
        .position(|l| l.contains("codex Plus"))
        .expect("codex");
    let above = s.lines().nth(title - 1).expect("line");
    assert!(!above.trim().is_empty(), "no gap when short:\n{s}");
}

#[test]
fn the_chart_spans_its_area() {
    let (mut app, _fake) = loaded();
    let s = render(&mut app, 160, 40);
    let right = s
        .lines()
        .filter_map(|l| {
            l.chars()
                .collect::<Vec<_>>()
                .iter()
                .rposition(|c| *c == '█')
        })
        .max()
        .expect("columns");
    // Eight daily columns from beside the legend to the right margin.
    assert!(right >= 150, "chart ends at {right}:\n{s}");
}

/// What follows a table (a note, Explore's total) comes right after its
/// rows, not at the foot of the screen.
#[test]
fn notes_and_totals_follow_their_table() {
    let (mut app, fake) = loaded();
    for (tab, row, after) in [
        ('3', " beta ", "outside any repository"),
        ('6', " codex ", "TOTAL"),
    ] {
        ch(&mut app, &fake, tab);
        let s = render(&mut app, 100, 36);
        let lines: Vec<&str> = s.lines().collect();
        let last = lines.iter().rposition(|l| l.contains(row)).expect("row");
        let note = s.lines().position(|l| l.contains(after)).expect("note");
        assert_eq!(note, last + 2, "tab {tab}:\n{s}");
    }
}

/// Control lines (`VIEW`, `GROUP`, `BY`) start their choices in one column.
#[test]
fn control_labels_line_up() {
    let (mut app, fake) = loaded();
    let col = |s: &str, label: &str| {
        let l = s
            .lines()
            .find(|l| l.starts_with(&format!(" {label} ")))
            .expect(label);
        l.char_indices()
            .skip(1 + label.len())
            .find(|(_, c)| *c != ' ')
            .map(|(i, _)| i)
    };
    ch(&mut app, &fake, '2');
    let view = col(&render(&mut app, 100, 30), "VIEW");
    ch(&mut app, &fake, '6');
    let by = col(&render(&mut app, 100, 30), "BY");
    ch(&mut app, &fake, '7');
    let group = col(&render(&mut app, 100, 30), "GROUP");
    assert_eq!(view, by);
    assert_eq!(by, group);
}

#[test]
fn update_is_non_modal_until_requested_and_can_be_dismissed() {
    let (mut app, fake) = loaded();
    ch(&mut app, &fake, 'U');
    assert!(!app.show_update);
    app.update = fake
        .available_update("0.1.0", tracti_model::UpdateChannel::Stable)
        .unwrap();
    assert_has(&render(&mut app, 80, 24), "U update v2.0.0");
    ch(&mut app, &fake, 'U');
    let screen = render(&mut app, 80, 24);
    assert_has(
        &screen,
        "https://github.com/anthonylu23/tracti/releases/tag/v2.0.0",
    );
    assert_has(&screen, "cargo install --locked --git");
    assert_has(&screen, "quit and print instructions");
    assert_has(&render(&mut app, 40, 18), "d  dismiss");
    ch(&mut app, &fake, '3');
    assert_eq!(app.tab, Tab::Overview);
    key(&mut app, &fake, KeyCode::Esc);
    assert!(!app.show_update);
    assert!(app.update.is_some());
    ch(&mut app, &fake, 'U');
    ch(&mut app, &fake, 'd');
    assert!(app.update.is_none());
    app.set_update(
        fake.available_update("0.1.0", tracti_model::UpdateChannel::Stable)
            .unwrap(),
    );
    assert!(!render(&mut app, 80, 24).contains("U update"));
    app.set_update(Some(tracti_model::Release {
        tag: "v2.0.1".into(),
    }));
    assert_has(&render(&mut app, 80, 24), "U update v2.0.1");
    ch(&mut app, &fake, 'U');
    app.set_update(None);
    assert!(!app.show_update);
}

#[test]
fn update_can_be_skipped_or_quit_with_tagged_install_instructions() {
    let (mut app, fake) = loaded();
    assert!(
        tracti_view::updates::check(
            Fake::new(),
            "0.1.0",
            tracti_model::UpdateChannel::Stable,
            true
        )
        .is_none()
    );
    app.update = fake
        .available_update("0.1.0", tracti_model::UpdateChannel::Stable)
        .unwrap();
    ch(&mut app, &fake, 'U');
    ch(&mut app, &fake, 'q');
    assert!(app.quit && app.show_update);
    assert!(
        crate::app::install_instructions(app.update.as_ref().unwrap())
            .ends_with("--tag v2.0.0 tracti")
    );
}

#[cfg(unix)]
#[test]
fn enter_in_update_panel_requests_install_instead_of_printing_instructions() {
    let (mut app, fake) = loaded();
    app.update = fake
        .available_update("0.1.0", tracti_model::UpdateChannel::Stable)
        .unwrap();
    ch(&mut app, &fake, 'U');
    key(&mut app, &fake, KeyCode::Enter);
    assert!(!app.quit, "unsupported installs keep the panel open");
    app.can_install = true;
    assert_has(&render(&mut app, 80, 24), "enter  update and restart");
    key(&mut app, &fake, KeyCode::Enter);
    assert!(app.quit && app.install_update);
}

#[test]
fn development_instructions_point_to_the_stamped_build() {
    let release = tracti_model::Release {
        tag: "v0.1.5-dev.42".into(),
    };
    let text = crate::app::install_instructions(&release);
    assert!(text.contains("tracti-v0.1.5-dev.42-"));
    assert!(text.contains("SHA256SUMS-v0.1.5-dev.42"));
    assert!(!text.contains("cargo install"));
}
