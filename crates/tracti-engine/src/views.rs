//! [`TractiApi`] for the local engine: sessions with roll-ups, the usage tree,
//! projects and accounts.

use crate::Engine;
use crate::peers::peer_config;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use tracti_model::api::{ApiResult, RangeQuery};
use tracti_model::{
    Account, Allocation, AllocationInput, AllocationKey, ApiError, CheckQuery, CheckResult, Cost,
    DiscoverQuery, EfficiencyQuery, EfficiencyTable, ForecastQuery, Machine, MachineSystem,
    MeterHistoryQuery, MeterSeries, MeterWindow, MiscEstimate, MiscQuery, NodeId, PeerCandidate,
    PeerInput, PeerKey, PlanShare, Probe, Project, ProjectSummary, Provider, Session, SessionKind,
    SessionQuery, Status, SystemQuery, TokenCounts, TractiApi, TreeNode, TreeNodeKind, TreeQuery,
    UnresolvedDir, UsageQuery, UsageTable, WindowForecast,
};
use tracti_store::usage::{SessionTotals, UNASSIGNED};

type Key = (Provider, String);

/// How recently a session must have been active to count as live.
const LIVE_WINDOW: chrono::Duration = chrono::Duration::minutes(10);

fn internal(e: anyhow::Error) -> ApiError {
    ApiError::internal(format!("{e:#}"))
}

/// Why usage cannot be filtered by a misc node.
pub(crate) const MISC_FILTER: &str = "misc is an estimate from plan meters without per-request rows, so usage cannot be filtered by it: use `tracti tree` or `tracti misc`";

pub(crate) fn validate_filter(filter: &[NodeId]) -> ApiResult<()> {
    if filter.iter().any(|n| matches!(n, NodeId::Misc { .. })) {
        return Err(ApiError::invalid(MISC_FILTER));
    }
    Ok(())
}

/// Sessions with their *own* totals applied, plus a parent index.
struct SessionSet {
    by_key: HashMap<Key, Session>,
    children: HashMap<Key, Vec<Key>>,
}

impl SessionSet {
    fn root_of(&self, key: &Key) -> Key {
        let mut cur = key.clone();
        let mut guard = 0;
        while let Some(parent) = self
            .by_key
            .get(&cur)
            .and_then(|s| s.parent_session_id.clone())
        {
            let pk = (cur.0, parent);
            if !self.by_key.contains_key(&pk) || guard > 64 {
                break;
            }
            cur = pk;
            guard += 1;
        }
        cur
    }
}

fn apply(s: &mut Session, t: &SessionTotals) {
    s.tokens += t.tokens;
    s.cost += t.cost;
    for m in &t.models {
        if !s.models.contains(m) {
            s.models.push(m.clone());
        }
    }
    if t.last_at > s.last_at {
        s.last_at = t.last_at;
    }
}

impl Engine {
    fn session_set(
        &self,
        from: Option<chrono::DateTime<chrono::Utc>>,
        to: Option<chrono::DateTime<chrono::Utc>>,
        filter: &[NodeId],
    ) -> ApiResult<(SessionSet, HashMap<Key, SessionTotals>)> {
        validate_filter(filter)?;
        let totals = self
            .store
            .session_totals(from, to, filter)
            .map_err(internal)?;
        Ok((self.index_sessions(totals.keys())?, totals))
    }

    fn index_sessions<'a>(&self, keys: impl Iterator<Item = &'a Key>) -> ApiResult<SessionSet> {
        let mut by_key: HashMap<Key, Session> = HashMap::new();
        for mut s in self.store.all_sessions().map_err(internal)? {
            // Redact before deriving tree labels as well as list and detail responses.
            if !self.config.privacy.session_titles {
                s.title = None;
            }
            by_key.insert((s.provider, s.session_id.clone()), s);
        }
        // Usage whose session line was never seen still needs a node.
        for key in keys {
            by_key.entry(key.clone()).or_insert_with(|| Session {
                provider: key.0,
                session_id: key.1.clone(),
                kind: SessionKind::Main,
                parent_session_id: None,
                agent_name: None,
                account_id: None,
                machine: self.machine.clone(),
                cwd: None,
                project_id: None,
                git_branch: None,
                title: None,
                models: Vec::new(),
                started_at: None,
                last_at: None,
                tokens: TokenCounts::default(),
                cost: Cost::default(),
                reported_cost_usd: None,
                launches: Vec::new(),
            });
        }
        let mut children: HashMap<Key, Vec<Key>> = HashMap::new();
        for (k, s) in &by_key {
            if let Some(p) = &s.parent_session_id {
                let pk = (k.0, p.clone());
                if by_key.contains_key(&pk) {
                    children.entry(pk).or_default().push(k.clone());
                }
            }
        }
        Ok(SessionSet { by_key, children })
    }

    fn session_label(s: &Session) -> String {
        if let Some(t) = &s.title {
            return t.clone();
        }
        if let Some(a) = &s.agent_name {
            return a.clone();
        }
        let short: String = s.session_id.chars().take(8).collect();
        format!("{} {short}", s.provider)
    }

    /// Every known project by id, with names that tell them apart
    /// ([`tracti_model::disambiguate_names`]).
    fn project_names(&self) -> ApiResult<HashMap<String, Project>> {
        let projects = self.store.projects().map_err(internal)?;
        let mut names: BTreeMap<String, String> = projects
            .iter()
            .map(|p| (p.id.clone(), p.name.clone()))
            .collect();
        tracti_model::disambiguate_names(&mut names);
        Ok(projects
            .into_iter()
            .map(|mut p| {
                if let Some(n) = names.remove(&p.id) {
                    p.name = n;
                }
                (p.id.clone(), p)
            })
            .collect())
    }
}

impl TractiApi for Engine {
    fn available_update(
        &self,
        current: &str,
        channel: tracti_model::UpdateChannel,
    ) -> ApiResult<Option<tracti_model::Release>> {
        tracti_release::available_update(current, channel)
    }

    fn usage(&self, q: &UsageQuery) -> ApiResult<UsageTable> {
        validate_filter(&q.filter)?;
        self.store.usage(q).map_err(internal)
    }

    fn sessions(&self, q: &SessionQuery) -> ApiResult<Vec<Session>> {
        let (set, totals) = self.session_set(q.from, q.to, &q.filter)?;
        let mut out: HashMap<Key, Session> = HashMap::new();
        for (key, t) in &totals {
            let target = if q.include_children {
                key.clone()
            } else {
                set.root_of(key)
            };
            let s = out
                .entry(target.clone())
                .or_insert_with(|| set.by_key[&target].clone());
            apply(s, t);
        }
        let now = chrono::Utc::now();
        let mut v: Vec<Session> = out
            .into_values()
            .filter(|s| !q.live || s.last_at.is_some_and(|t| now - t <= LIVE_WINDOW))
            .collect();
        v.sort_by(|a, b| {
            b.last_at
                .cmp(&a.last_at)
                .then(a.session_id.cmp(&b.session_id))
        });
        if let Some(limit) = q.limit {
            v.truncate(limit);
        }
        // Launches are few: one read for the whole list.
        let mut launches = self.store.all_launches().map_err(internal)?;
        for s in &mut v {
            s.launches = launches
                .remove(&(s.provider, s.session_id.clone()))
                .unwrap_or_default();
        }
        Ok(v)
    }

    fn session(&self, provider: Provider, session_id: &str) -> ApiResult<Session> {
        let node = NodeId::Session {
            provider,
            session_id: session_id.to_string(),
        };
        let (set, totals) = self.session_set(None, None, std::slice::from_ref(&node))?;
        let key = (provider, session_id.to_string());
        let mut s = set
            .by_key
            .get(&key)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("no session {node}")))?;
        for t in totals.values() {
            apply(&mut s, t); // the filter already limited totals to this session and its descendants
        }
        s.launches = self
            .store
            .launches_of(provider, session_id)
            .map_err(internal)?;
        Ok(s)
    }

    fn tree(&self, q: &TreeQuery) -> ApiResult<TreeNode> {
        let filter: Vec<NodeId> = q.root.iter().cloned().collect();
        validate_filter(&filter)?;
        let by_account = self
            .store
            .sessions_by_account(q.from, q.to, &filter)
            .map_err(internal)?;
        let set = self.index_sessions(by_account.values().flat_map(|map| map.keys()))?;
        let projects = self.project_names()?;

        /// Lineage deeper than this is treated as corrupt (e.g. a parent cycle).
        const MAX_LINEAGE_DEPTH: usize = 64;

        // Build a session subtree; returns None when it has no usage in range.
        fn session_node(
            key: &Key,
            set: &SessionSet,
            totals: &HashMap<Key, SessionTotals>,
            depth: usize,
        ) -> Option<TreeNode> {
            if depth > MAX_LINEAGE_DEPTH {
                return None;
            }
            let s = &set.by_key[key];
            let mut kids: Vec<TreeNode> = set
                .children
                .get(key)
                .into_iter()
                .flatten()
                .filter_map(|c| session_node(c, set, totals, depth + 1))
                .collect();
            let own = totals.get(key);
            if own.is_none() && kids.is_empty() {
                return None;
            }
            kids.sort_by(|a, b| b.cost.total().total_cmp(&a.cost.total()));
            let mut node = TreeNode {
                id: Some(NodeId::Session {
                    provider: key.0,
                    session_id: key.1.clone(),
                }),
                kind: TreeNodeKind::Session,
                label: Engine::session_label(s),
                tokens: TokenCounts::default(),
                cost: Cost::default(),
                requests: 0,
                last_at: None,
                children: Vec::new(),
                plan: None,
            };
            if let Some(t) = own {
                node.tokens += t.tokens;
                node.cost += t.cost;
                node.requests += t.requests;
                node.last_at = t.last_at;
            }
            for k in &kids {
                node.tokens += k.tokens;
                node.cost += k.cost;
                node.requests += k.requests;
                node.last_at = node.last_at.max(k.last_at);
            }
            node.children = kids;
            Some(node)
        }

        // account → project → top-level sessions
        let mut groups: BTreeMap<(Provider, String), BTreeMap<String, Vec<TreeNode>>> =
            BTreeMap::new();
        for (account, totals) in by_account {
            let roots: BTreeSet<Key> = totals.keys().map(|k| set.root_of(k)).collect();
            for key in &roots {
                let Some(node) = session_node(key, &set, &totals, 0) else {
                    continue;
                };
                let proj = set.by_key[key]
                    .project_id
                    .clone()
                    .unwrap_or_else(|| UNASSIGNED.to_string());
                groups
                    .entry(account.clone())
                    .or_default()
                    .entry(proj)
                    .or_default()
                    .push(node);
            }
        }

        fn sum_into(parent: &mut TreeNode) {
            for c in &parent.children {
                parent.tokens += c.tokens;
                parent.cost += c.cost;
                parent.requests += c.requests;
                parent.last_at = parent.last_at.max(c.last_at);
            }
            parent
                .children
                .sort_by(|a, b| b.cost.total().total_cmp(&a.cost.total()));
        }
        let blank = |id: Option<NodeId>, kind, label: String| TreeNode {
            id,
            kind,
            label,
            tokens: TokenCounts::default(),
            cost: Cost::default(),
            requests: 0,
            last_at: None,
            children: Vec::new(),
            plan: None,
        };
        // Misc belongs to an account, not to a project, session or
        // machine: only whole-account trees get misc nodes.
        let with_misc = matches!(
            q.root,
            None | Some(NodeId::Account { .. }) | Some(NodeId::Provider(_))
        );

        let accounts: HashMap<Key, Account> = self
            .accounts()?
            .into_iter()
            .map(|a| {
                (
                    (a.provider, tracti_model::ids::account_key(&a.account_id)),
                    a,
                )
            })
            .collect();
        let mut root = blank(None, TreeNodeKind::Root, "all usage".into());
        for ((provider, acct), by_project) in groups {
            let label = match accounts.get(&(provider, acct.clone())) {
                Some(a) => {
                    let name = a
                        .label
                        .clone()
                        .unwrap_or_else(|| acct.chars().take(8).collect());
                    match &a.plan {
                        Some(plan) => format!("{provider} · {plan} · {name}"),
                        None => format!("{provider} · {name}"),
                    }
                }
                None => format!("{provider} · {}", acct.chars().take(8).collect::<String>()),
            };
            let mut anode = blank(
                Some(NodeId::Account {
                    provider,
                    account_id: acct.clone(),
                }),
                TreeNodeKind::Account,
                label,
            );
            for (proj, sessions) in by_project {
                let label = projects
                    .get(&proj)
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| {
                        if proj == UNASSIGNED {
                            "no project".into()
                        } else {
                            proj.clone()
                        }
                    });
                let mut pnode = blank(Some(NodeId::Project(proj)), TreeNodeKind::Project, label);
                pnode.children = sessions;
                sum_into(&mut pnode);
                anode.children.push(pnode);
            }
            sum_into(&mut anode);
            // Added after summing: misc is an estimate, never part of totals.
            if let Some(id) = tracti_model::ids::account_id(&acct).filter(|_| with_misc) {
                for &pool in tracti_model::QuotaPool::for_provider(provider) {
                    let Some(share) = self
                        .plan_share(provider, id, pool, q.from, q.to)
                        .map_err(internal)?
                    else {
                        continue;
                    };
                    // An account with two independent pools has no single
                    // plan percentage. Each misc child carries its own meter.
                    let label = if pool == tracti_model::QuotaPool::Plan {
                        anode.plan = Some(PlanShare {
                            local_cost_usd: None,
                            percent_per_usd: None,
                            misc_percent: None,
                            misc_low: None,
                            misc_high: None,
                            est_cost_usd: None,
                            confidence: None,
                            ..share.clone()
                        });
                        "misc".into()
                    } else {
                        format!("{} misc", pool.label())
                    };
                    let mut misc = blank(
                        Some(NodeId::Misc {
                            provider,
                            account_id: id.to_owned(),
                            scope: pool.scope().to_owned(),
                        }),
                        TreeNodeKind::Misc,
                        label,
                    );
                    misc.plan = Some(share);
                    anode.children.push(misc);
                }
            }
            root.children.push(anode);
        }
        sum_into(&mut root);

        if let Some(depth) = q.depth {
            fn trim(n: &mut TreeNode, left: usize) {
                if left == 0 {
                    n.children.clear();
                } else {
                    n.children.iter_mut().for_each(|c| trim(c, left - 1));
                }
            }
            trim(&mut root, depth);
        }
        Ok(root)
    }

    fn accounts(&self) -> ApiResult<Vec<Account>> {
        let mut v = self.store.accounts().map_err(internal)?;
        for a in &mut v {
            if a.label.is_none() {
                a.label = self.account_label(a.provider, &a.account_id);
            }
        }
        Ok(v)
    }

    fn machines(&self) -> ApiResult<Vec<Machine>> {
        self.store.machines().map_err(internal)
    }

    fn projects(&self, q: &RangeQuery) -> ApiResult<Vec<ProjectSummary>> {
        let (set, totals) = self.session_set(q.from, q.to, &[])?;
        let names = self.project_names()?;
        let mut acc: BTreeMap<String, ProjectSummary> = BTreeMap::new();
        for (key, t) in &totals {
            let s = &set.by_key[key];
            let id = s
                .project_id
                .clone()
                .unwrap_or_else(|| UNASSIGNED.to_string());
            let e = acc.entry(id.clone()).or_insert_with(|| ProjectSummary {
                project: names.get(&id).cloned().unwrap_or(Project {
                    name: if id == UNASSIGNED {
                        "no project".into()
                    } else {
                        id.clone()
                    },
                    id: id.clone(),
                    root: None,
                    remote: None,
                }),
                sessions: 0,
                machines: Vec::new(),
                tokens: TokenCounts::default(),
                cost: Cost::default(),
                last_active: None,
            });
            e.tokens += t.tokens;
            e.cost += t.cost;
            e.last_active = e.last_active.max(t.last_at);
            if s.kind != SessionKind::Subagent {
                e.sessions += 1;
            }
            if !e.machines.contains(&s.machine) {
                e.machines.push(s.machine.clone());
            }
        }
        let mut v: Vec<_> = acc.into_values().collect();
        v.sort_by(|a, b| b.cost.total().total_cmp(&a.cost.total()));
        Ok(v)
    }

    fn unresolved(&self, q: &RangeQuery) -> ApiResult<Vec<UnresolvedDir>> {
        let (set, totals) = self.session_set(q.from, q.to, &[])?;
        let mut acc: BTreeMap<(String, String), UnresolvedDir> = BTreeMap::new();
        for (key, t) in &totals {
            let s = &set.by_key[key];
            if s.project_id
                .as_deref()
                .is_some_and(|id| !tracti_model::is_dir_project(id))
            {
                continue;
            }
            let cwd = s.cwd.clone().unwrap_or_else(|| "(unknown)".into());
            let e = acc
                .entry((cwd.clone(), s.machine.clone()))
                .or_insert_with(|| UnresolvedDir {
                    cwd,
                    machine: s.machine.clone(),
                    sessions: 0,
                    cost: Cost::default(),
                });
            e.cost += t.cost;
            if s.kind != SessionKind::Subagent {
                e.sessions += 1;
            }
        }
        let mut v: Vec<_> = acc.into_values().collect();
        v.sort_by(|a, b| b.cost.total().total_cmp(&a.cost.total()));
        Ok(v)
    }

    fn meters(&self) -> ApiResult<Vec<MeterWindow>> {
        self.store.meters().map_err(internal)
    }

    fn pricing(&self) -> ApiResult<Vec<tracti_model::PricingTable>> {
        self.pricing_tables().map_err(ApiError::internal)
    }
    fn status(&self) -> ApiResult<Status> {
        Ok(Status {
            source: self.source,
            machine: self.machine.clone(),
            version: crate::VERSION.to_string(),
            now: chrono::Utc::now(),
            db_id: self.db_id.clone(),
            machines: self.store.machines().map_err(internal)?,
            peers: self
                .store
                .peer_states()
                .map_err(internal)?
                .into_iter()
                .map(|p| tracti_model::PeerStatus {
                    peer: p.peer,
                    machine: p.machine,
                    last_pull: p.last_pull,
                    last_attempt: p.last_attempt,
                    last_error: p.last_error,
                })
                .collect(),
            meter_polls: self
                .store
                .meter_polls()
                .map_err(internal)?
                .into_iter()
                .map(|a| tracti_model::MeterPollStatus {
                    provider: a.provider,
                    account_id: a.account_id,
                    last_attempt: a.poll.last_attempt,
                    last_ok: a.poll.last_ok,
                    next_at: a.poll.next_at,
                    backoff_secs: a.poll.backoff_secs,
                    last_error: a.poll.last_error,
                    newest_reading: a.newest_reading,
                })
                .collect(),
        })
    }

    fn meter_history(&self, q: &MeterHistoryQuery) -> ApiResult<Vec<MeterSeries>> {
        self.meter_history_impl(q)
    }

    fn forecast(&self, q: &ForecastQuery) -> ApiResult<Vec<WindowForecast>> {
        self.forecast_impl(q)
    }

    fn resets(&self, q: &tracti_model::ResetsQuery) -> ApiResult<tracti_model::Resets> {
        self.resets_impl(q)
    }

    fn misc(&self, q: &MiscQuery) -> ApiResult<Vec<MiscEstimate>> {
        self.misc_impl(q)
    }

    fn efficiency(&self, q: &EfficiencyQuery) -> ApiResult<EfficiencyTable> {
        self.efficiency_impl(q)
    }

    fn allocations(&self) -> ApiResult<Vec<Allocation>> {
        self.allocations_impl()
    }

    fn put_allocation(&self, a: &AllocationInput) -> ApiResult<Allocation> {
        self.put_allocation_impl(a)
    }

    fn delete_allocation(&self, k: &AllocationKey) -> ApiResult<()> {
        self.delete_allocation_impl(k)
    }

    fn check(&self, q: &CheckQuery) -> ApiResult<CheckResult> {
        self.check_impl(q)
    }

    fn system(&self, q: &SystemQuery) -> ApiResult<Vec<MachineSystem>> {
        let mut samples = self
            .store
            .system(q.machine.as_deref(), q.history_from)
            .map_err(internal)?;
        // Every known machine, in `machines` order; those that never
        // reported (an older tracti) without a sample.
        let mut out = Vec::new();
        for m in self.store.machines().map_err(internal)? {
            if q.machine.as_ref().is_some_and(|w| *w != m.name) {
                continue;
            }
            match samples.iter().position(|s| s.machine == m.name) {
                Some(i) => out.push(samples.remove(i)),
                None => out.push(MachineSystem {
                    machine: m.name,
                    latest: None,
                    history: Vec::new(),
                }),
            }
        }
        out.extend(samples);
        Ok(out)
    }

    fn discover_peers(&self, q: &DiscoverQuery) -> ApiResult<Vec<PeerCandidate>> {
        let found = self.peers_found(None)?;
        let program = crate::peers::ssh::ssh_program();
        Ok(crate::peers::discover(
            &found,
            q,
            &program,
            crate::peers::probe::PROBE_TIMEOUT,
        ))
    }

    fn probe_peer(&self, p: &PeerInput) -> ApiResult<Probe> {
        let peer = peer_config(p)?;
        let found = self.peers_found(Some(&peer.ssh))?;
        let program = crate::peers::ssh::ssh_program();
        Ok(crate::peers::probe_one(
            &found,
            &peer,
            &program,
            crate::peers::probe::PROBE_TIMEOUT,
        ))
    }

    fn add_peer(&self, p: &PeerInput) -> ApiResult<PeerCandidate> {
        let peer = peer_config(p)?;
        crate::peers::config_edit::add_peer(self.config_file()?, &peer)?;
        Ok(PeerCandidate {
            label: peer.ssh.clone(),
            target: peer.ssh,
            sources: vec![tracti_model::CandidateSource::Configured],
            configured: true,
            command: peer.command,
            tailnet: None,
            probe: None,
        })
    }

    fn remove_peer(&self, k: &PeerKey) -> ApiResult<()> {
        crate::peers::config_edit::remove_peer(self.config_file()?, k.ssh.trim())?;
        // What was pulled from it stays; its position goes, so adding it
        // again pulls from the start (ingestion never double counts).
        self.store
            .delete_peer_state(k.ssh.trim())
            .map_err(internal)?;
        Ok(())
    }
}
