//! Allocations (stored, synchronized; latest edit wins) and the check of a
//! node against the allocations on it and its ancestors.
//!
//! A misc node (`misc:<provider>:<account>`) is checked against the misc
//! estimate: its plan % is the misc of the account's current plan window
//! (`five_hour`, `weekly`) or over the calendar period (`day`, `month`),
//! and its USD is that % divided by the account's factor. Without a
//! calibration it cannot be compared with any limit (`unknown`).

mod pools;

use crate::Engine;
use chrono::{DateTime, Datelike, Duration, FixedOffset, NaiveDate, TimeZone, Utc};
use tracti_model::api::ApiResult;
use tracti_model::ids::{account_id as raw_account, account_key};
use tracti_model::{
    AllocState, AllocWindow, Allocation, AllocationInput, AllocationKey, AllocationRecord,
    AllocationStatus, ApiError, CheckQuery, CheckResult, Dim, Limit, MeterWindow, MiscQuery,
    NodeId, PercentSource, Provider, QuotaPool, TractiApi, UsageQuery, WindowBasis,
};

fn internal(e: anyhow::Error) -> ApiError {
    ApiError::internal(format!("{e:#}"))
}

/// Node kinds an allocation can hang on.
fn allocatable(node: &NodeId) -> bool {
    matches!(
        node,
        NodeId::Account { .. }
            | NodeId::Project(_)
            | NodeId::Machine(_)
            | NodeId::Session { .. }
            | NodeId::Provider(_)
            | NodeId::Misc { .. }
            | NodeId::Tag(_)
            | NodeId::Pane(_)
    )
}

const NOT_ALLOCATABLE: &str = "allocations hang on accounts, projects, machines, sessions, providers, tags, Rex panes or misc nodes";

impl Engine {
    pub(crate) fn allocations_impl(&self) -> ApiResult<Vec<Allocation>> {
        self.store.allocations().map_err(internal)
    }

    pub(crate) fn put_allocation_impl(&self, a: &AllocationInput) -> ApiResult<Allocation> {
        if !allocatable(&a.node) {
            return Err(ApiError::invalid(format!(
                "{NOT_ALLOCATABLE}, not {} nodes",
                a.node.kind()
            )));
        }
        match a.limit {
            Limit::Usd(v) if !v.is_finite() || v < 0.0 => {
                return Err(ApiError::invalid(
                    "a USD limit must be a non-negative number",
                ));
            }
            Limit::Percent(v) if !v.is_finite() || !(0.0..=100.0).contains(&v) => {
                return Err(ApiError::invalid(
                    "a percent limit must be between 0 and 100",
                ));
            }
            Limit::Percent(_) if window_minutes(a.window).is_none() => {
                return Err(ApiError::invalid(format!(
                    "a percent limit is a share of a plan window: use five_hour or weekly, or --usd for a {} limit",
                    a.window
                )));
            }
            _ => {}
        }
        if let NodeId::Misc {
            provider, scope, ..
        } = &a.node
            && QuotaPool::for_meter(*provider, scope).is_none()
        {
            return Err(ApiError::invalid("misc requires a supported quota pool"));
        }
        self.edit_allocation(&a.node, a.window, Some(a.limit), a.note.clone())?
            .into_live()
            .ok_or_else(|| ApiError::internal("the stored allocation has no limit"))
    }

    pub(crate) fn delete_allocation_impl(&self, k: &AllocationKey) -> ApiResult<()> {
        self.edit_allocation(&k.node, k.window, None, None)?;
        Ok(())
    }

    fn edit_allocation(
        &self,
        node: &NodeId,
        window: AllocWindow,
        limit: Option<Limit>,
        note: Option<String>,
    ) -> ApiResult<AllocationRecord> {
        self.store
            .tx_shared(|tx| {
                tx.edit_allocation(AllocationRecord {
                    node: node.clone(),
                    window,
                    limit,
                    note,
                    updated_at: Utc::now(),
                    updated_on: self.machine.clone(),
                })
            })
            .map_err(internal)?
            .ok_or_else(|| ApiError::not_found(format!("no {window} allocation on {node}")))
    }

    pub(crate) fn check_impl(&self, q: &CheckQuery) -> ApiResult<CheckResult> {
        self.check_at(q, Utc::now())
    }

    pub(super) fn check_at(&self, q: &CheckQuery, now: DateTime<Utc>) -> ApiResult<CheckResult> {
        if !allocatable(&q.node) {
            return Err(ApiError::invalid(format!(
                "{NOT_ALLOCATABLE}, not {} nodes",
                q.node.kind()
            )));
        }
        let allocations = self.store.allocations().map_err(internal)?;
        let chain = if q.own_only {
            vec![q.node.clone()]
        } else {
            self.check_chain(&q.node, now)?
        };
        let mut ctx = Ctx {
            now,
            tz_offset_secs: q.tz_offset_secs,
            meters: None,
        };
        let mut statuses = Vec::new();
        for node in &chain {
            for a in allocations.iter().filter(|a| &a.node == node) {
                statuses.extend(self.evaluate(a, &mut ctx)?);
            }
        }
        let state = statuses
            .iter()
            .map(|s| s.state)
            .max_by_key(|s| s.severity())
            .unwrap_or(AllocState::Ok);
        let warnings = statuses.iter().filter_map(warning).collect();
        Ok(CheckResult {
            node: q.node.clone(),
            chain,
            state,
            statuses,
            warnings,
        })
    }

    /// The node and the nodes whose usage contains it, nearest first (see
    /// [`CheckQuery`]). Containment comes from the node's usage over all
    /// time, so a node that has not been used recently still sees the
    /// allocations above it.
    fn check_chain(&self, node: &NodeId, now: DateTime<Utc>) -> ApiResult<Vec<NodeId>> {
        let mut chain = vec![node.clone()];
        match node {
            NodeId::Session {
                provider,
                session_id,
            } => {
                for p in self
                    .store
                    .session_ancestors(*provider, session_id)
                    .map_err(internal)?
                {
                    chain.push(NodeId::Session {
                        provider: *provider,
                        session_id: p,
                    });
                }
                // Its current launch's tags (each with the tags above it)
                // and Rex pane: their usage contains the session's from now on.
                if let Some(l) = self
                    .store
                    .launch_in_effect(*provider, session_id, now)
                    .map_err(internal)?
                {
                    for t in &l.tags {
                        chain.extend(tag_and_parents(t).map(NodeId::Tag));
                    }
                    chain.extend(l.rex_block.filter(|b| !b.is_empty()).map(NodeId::Pane));
                }
                let rows =
                    self.usage_rows(node, &[Dim::Project, Dim::Account, Dim::Machine], None, now)?;
                let col = |d: Dim| -> Vec<String> {
                    let mut v: Vec<String> = Vec::new();
                    for r in &rows {
                        let k = &r.key[&d];
                        if !v.contains(k) {
                            v.push(k.clone());
                        }
                    }
                    v
                };
                chain.extend(col(Dim::Project).into_iter().map(NodeId::Project));
                chain.extend(
                    col(Dim::Account)
                        .into_iter()
                        .map(|account_id| NodeId::Account {
                            provider: *provider,
                            account_id,
                        }),
                );
                chain.extend(col(Dim::Machine).into_iter().map(NodeId::Machine));
                chain.push(NodeId::Provider(*provider));
            }
            NodeId::Project(_) | NodeId::Tag(_) | NodeId::Pane(_) => {
                if let NodeId::Tag(t) = node {
                    chain.extend(tag_and_parents(t).skip(1).map(NodeId::Tag));
                }
                let accounts = self.accounts_of(node, None, now)?;
                let mut providers: Vec<Provider> = Vec::new();
                for (p, a) in accounts {
                    if !providers.contains(&p) {
                        providers.push(p);
                    }
                    chain.push(NodeId::Account {
                        provider: p,
                        account_id: a,
                    });
                }
                chain.extend(providers.into_iter().map(NodeId::Provider));
            }
            NodeId::Account { provider, .. } => chain.push(NodeId::Provider(*provider)),
            NodeId::Misc {
                provider,
                account_id,
                ..
            } => {
                chain.push(NodeId::Account {
                    provider: *provider,
                    account_id: account_key(account_id),
                });
                chain.push(NodeId::Provider(*provider));
            }
            _ => {}
        }
        let mut seen = std::collections::HashSet::new();
        chain.retain(|n| seen.insert(n.clone()));
        Ok(chain)
    }

    /// The node's usage grouped by `dims`, all time or from `from`, most
    /// expensive first.
    fn usage_rows(
        &self,
        node: &NodeId,
        dims: &[Dim],
        from: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> ApiResult<Vec<tracti_model::UsageRow>> {
        let mut rows = TractiApi::usage(
            self,
            &UsageQuery {
                from,
                to: Some(through(now)),
                group_by: dims.to_vec(),
                filter: vec![node.clone()],
                ..Default::default()
            },
        )?
        .rows;
        rows.sort_by(|a, b| b.cost.total().total_cmp(&a.cost.total()));
        Ok(rows)
    }

    /// Account grouping keys, including unowned usage, most expensive first.
    fn accounts_of(
        &self,
        node: &NodeId,
        from: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> ApiResult<Vec<(Provider, String)>> {
        Ok(self
            .usage_rows(node, &[Dim::Provider, Dim::Account], from, now)?
            .into_iter()
            .filter_map(|r| {
                let p: Provider = r.key[&Dim::Provider].parse().ok()?;
                let a = r.key[&Dim::Account].clone();
                Some((p, a))
            })
            .collect())
    }

    /// The account whose plan window a `five_hour`/`weekly` allocation on
    /// `node` follows: the node itself for an account, else the account
    /// with most of the node's usage in the last window length (or ever,
    /// if it has none that recent).
    fn reference_account(
        &self,
        node: &NodeId,
        len: Duration,
        now: DateTime<Utc>,
    ) -> ApiResult<Option<(Provider, String)>> {
        if let NodeId::Account {
            provider,
            account_id,
        } = node
        {
            return Ok(raw_account(account_id).map(|id| (*provider, id.to_owned())));
        }
        for from in [Some(now - len), None] {
            if let Some(a) = self
                .accounts_of(node, from, now)?
                .into_iter()
                .find_map(|(p, key)| raw_account(&key).map(|id| (p, id.to_owned())))
            {
                return Ok(Some(a));
            }
        }
        Ok(None)
    }

    /// API-equivalent cost of the usage under every node of `filter` (AND
    /// across kinds) since `from`, and the requests left unpriced.
    fn cost_since(
        &self,
        filter: Vec<NodeId>,
        from: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> ApiResult<(f64, u64)> {
        let t = TractiApi::usage(
            self,
            &UsageQuery {
                from: Some(from),
                to: Some(through(now)),
                filter,
                ..Default::default()
            },
        )?;
        Ok((t.total.cost.total(), t.total.unpriced_requests))
    }

    fn evaluate(&self, a: &Allocation, ctx: &mut Ctx) -> ApiResult<Vec<AllocationStatus>> {
        if let NodeId::Misc {
            provider,
            account_id,
            scope,
        } = &a.node
        {
            let pool = QuotaPool::for_meter(*provider, scope)
                .ok_or_else(|| ApiError::invalid("unsupported misc pool"))?;
            return Ok(vec![
                self.evaluate_misc(a, *provider, account_id, pool, ctx)?,
            ]);
        }
        let now = ctx.now;
        let mut notes: Vec<String> = Vec::new();
        let mut account = None;
        let mut used_percent = None;
        let mut percent_source = None;
        let (start, end, basis, used_usd, unpriced) = match window_minutes(a.window) {
            None => {
                let (start, end) = calendar_period(a.window, now, ctx.tz_offset_secs);
                let (used, unpriced) = self.cost_since(vec![a.node.clone()], start, now)?;
                if matches!(a.limit, Limit::Percent(_)) {
                    notes.push(format!(
                        "a percent limit needs a plan window (five_hour or weekly), not {}",
                        a.window
                    ));
                }
                (start, end, WindowBasis::Calendar, used, unpriced)
            }
            Some(minutes) => {
                let len = Duration::minutes(minutes as i64);
                // A provider-wide Antigravity limit checks every login.
                if matches!(a.node, NodeId::Provider(Provider::Antigravity)) {
                    return self.evaluate_pools(a, None, minutes, ctx);
                }
                let acct = self.reference_account(&a.node, len, now)?;
                if node_provider(&a.node) == Some(Provider::Antigravity)
                    || matches!(acct, Some((Provider::Antigravity, _)))
                {
                    return self.evaluate_pools(
                        a,
                        acct.as_ref().map(|(_, id)| id.as_str()),
                        minutes,
                        ctx,
                    );
                }
                let reading = match &acct {
                    Some((p, id)) => ctx.meter(self, *p, id, minutes)?,
                    None => None,
                };
                let acct_node = acct.as_ref().map(|(p, id)| NodeId::Account {
                    provider: *p,
                    account_id: account_key(id),
                });
                let current = reading
                    .as_ref()
                    .filter(|m| m.resets_at.is_some_and(|r| r > now));
                let (start, end, basis) = match current.and_then(|m| m.resets_at) {
                    Some(resets) => (resets - len, resets, WindowBasis::Meter),
                    None => {
                        let why = match (&acct_node, &reading) {
                            (None, _) => "no account has used this node".to_string(),
                            (Some(n), Some(m)) if m.resets_at.is_some() => format!(
                                "the latest {} reading of {n} is from a window that has reset",
                                a.window
                            ),
                            (Some(n), _) => format!("no {} reading of {n}", a.window),
                        };
                        notes.push(format!("{why}: rolling {} up to now", human_len(minutes)));
                        (now - len, now, WindowBasis::Rolling)
                    }
                };
                let (used, unpriced) = self.cost_since(vec![a.node.clone()], start, now)?;
                // Plan percent: exact from the meter for the account itself,
                // else the node's usage on that account times the learned
                // factor.
                if let (Some(m), NodeId::Account { .. }) = (current, &a.node) {
                    used_percent = Some(m.used_percent);
                    percent_source = Some(PercentSource::Meter);
                } else if let Some((p, id)) = &acct {
                    match self.calibration_at(*p, id, minutes, now) {
                        Some(cal) => {
                            let change = self.store.plan_history(*p, id).map_err(internal)?.iter()
                                .skip(1).rev().find(|period| period.since <= now).map(|p| p.since);
                            let plan_start = change.map_or(start, |t| t.max(start));
                            let on_account = if matches!(a.node, NodeId::Account { .. }) {
                                self.cost_since(vec![a.node.clone()], plan_start, now)?.0
                            } else {
                                self.cost_since(
                                    vec![a.node.clone(), acct_node.clone().expect("account")],
                                    plan_start,
                                    now,
                                )?
                                .0
                            };
                            used_percent = Some(on_account * cal.percent_per_usd);
                            percent_source = Some(PercentSource::Calibration);
                        }
                        None if matches!(a.limit, Limit::Percent(_)) => notes.push(format!(
                            "no cost-to-plan-% calibration for the {} window of {} yet (it needs meter readings alongside local usage)",
                            a.window, acct_node.as_ref().expect("account")
                        )),
                        None => {}
                    }
                }
                account = acct_node;
                (start, end, basis, used, unpriced)
            }
        };
        if unpriced > 0 {
            notes.push(format!(
                "{unpriced} request(s) of unknown models are not counted"
            ));
        }
        let (fraction, state) = match a.limit {
            Limit::Usd(limit) => compare(used_usd, limit),
            Limit::Percent(limit) => match used_percent {
                Some(used) => compare(used, limit),
                None => (None, AllocState::Unknown),
            },
        };
        Ok(vec![AllocationStatus {
            pool: None,
            allocation: a.clone(),
            window_start: Some(start),
            window_end: Some(end),
            basis,
            account,
            used_usd,
            used_percent,
            percent_source,
            fraction,
            state,
            note: (!notes.is_empty()).then(|| notes.join("; ")),
        }])
    }
}

impl Engine {
    /// An allocation on a misc node: the misc estimate of the account's
    /// current plan window (`five_hour`, `weekly`) or of the calendar
    /// period so far (`day`, `month`), in plan % and in USD (% ÷ factor).
    fn evaluate_misc(
        &self,
        a: &Allocation,
        provider: Provider,
        account_id: &str,
        pool: QuotaPool,
        ctx: &Ctx,
    ) -> ApiResult<AllocationStatus> {
        let now = ctx.now;
        let acct_node = NodeId::Account {
            provider,
            account_id: account_key(account_id),
        };
        let mut notes: Vec<String> = Vec::new();
        let (start, end, basis, misc, factor) = match window_minutes(a.window) {
            Some(minutes) => {
                let len = Duration::minutes(minutes as i64);
                let est = self
                    .misc_at(
                        &MiscQuery {
                            provider: Some(provider),
                            account_id: Some(account_id.to_string()),
                            window_minutes: Some(minutes),
                            past_windows: 0,
                        },
                        now,
                    )?
                    .into_iter()
                    .find(|e| e.scope == pool.scope())
                    .filter(|e| e.resets_at.is_some_and(|r| r > now));
                match est {
                    Some(e) => {
                        let end = e.resets_at.expect("filtered");
                        let factor = e.calibration.as_ref().map(|c| c.percent_per_usd);
                        if e.incomplete {
                            notes.push(
                                "some requests have no model or price, so misc is unknown".into(),
                            );
                        } else if factor.is_none() {
                            notes.push(format!(
                                "no cost-to-plan-% calibration for the {} window of {acct_node} yet: misc is unknown",
                                a.window
                            ));
                        }
                        (
                            e.window_start.unwrap_or(end - len),
                            end,
                            WindowBasis::Meter,
                            e.misc_percent,
                            factor,
                        )
                    }
                    None => {
                        notes.push(format!(
                            "no current {} reading of {acct_node}: misc is unknown",
                            a.window
                        ));
                        (now - len, now, WindowBasis::Rolling, None, None)
                    }
                }
            }
            None => {
                let (start, end) = calendar_period(a.window, now, ctx.tz_offset_secs);
                let share = self
                    .plan_share_at(
                        provider,
                        account_id,
                        pool,
                        Some(start),
                        Some(through(now)),
                        now,
                    )
                    .map_err(internal)?;
                match &share {
                    None => notes.push(format!("{acct_node} has no plan meter readings")),
                    Some(s) if s.used_percent.is_none() => notes.push(format!(
                        "no plan meter reading of {acct_node} this {}",
                        a.window
                    )),
                    Some(s) if s.incomplete => notes
                        .push("some requests have no model or price, so misc is unknown".into()),
                    Some(s) if s.percent_per_usd.is_none() => notes.push(format!(
                        "no cost-to-plan-% calibration for {acct_node} yet: misc is unknown"
                    )),
                    Some(_) => {}
                }
                if matches!(a.limit, Limit::Percent(_)) {
                    notes.push(format!(
                        "a percent limit needs a plan window (five_hour or weekly), not {}",
                        a.window
                    ));
                }
                let (misc, factor) =
                    share.map_or((None, None), |s| (s.misc_percent, s.percent_per_usd));
                (start, end, WindowBasis::Calendar, misc, factor)
            }
        };
        let used_usd = match (misc, factor) {
            (Some(m), Some(f)) if f > 0.0 => Some(m / f),
            _ => None,
        };
        let (fraction, state) = match (a.limit, misc, used_usd) {
            (Limit::Usd(limit), _, Some(usd)) => compare(usd, limit),
            (Limit::Percent(limit), Some(m), _) if basis != WindowBasis::Calendar => {
                compare(m, limit)
            }
            _ => (None, AllocState::Unknown),
        };
        Ok(AllocationStatus {
            pool: (pool != QuotaPool::Plan).then_some(pool),
            allocation: a.clone(),
            window_start: Some(start),
            window_end: Some(end),
            basis,
            account: Some(acct_node),
            used_usd: used_usd.unwrap_or(0.0),
            used_percent: misc,
            percent_source: misc.map(|_| PercentSource::Misc),
            fraction,
            state,
            note: (!notes.is_empty()).then(|| notes.join("; ")),
        })
    }
}

/// Usage queries are half-open and stored at millisecond precision.
fn through(now: DateTime<Utc>) -> DateTime<Utc> {
    now + Duration::milliseconds(1)
}

/// Share of a limit at which an allocation warns.
const WARN_AT: f64 = 0.8;

/// Per-check state: the clock, and the latest meter readings (read once).
struct Ctx {
    now: DateTime<Utc>,
    tz_offset_secs: i32,
    meters: Option<Vec<MeterWindow>>,
}

impl Ctx {
    fn readings(&mut self, engine: &Engine) -> ApiResult<&[MeterWindow]> {
        if self.meters.is_none() {
            self.meters = Some(
                engine
                    .store
                    .meters_at(self.now.timestamp_millis())
                    .map_err(internal)?,
            );
        }
        Ok(self.meters.as_deref().unwrap_or_default())
    }

    /// The latest plan-wide reading of an account's window of this length.
    fn meter(
        &mut self,
        engine: &Engine,
        provider: Provider,
        account_id: &str,
        minutes: u64,
    ) -> ApiResult<Option<MeterWindow>> {
        Ok(self
            .readings(engine)?
            .iter()
            .find(|m| {
                m.provider == provider
                    && m.account_id.as_deref() == Some(account_id)
                    && m.window_minutes == minutes
                    && m.scope.is_empty()
            })
            .cloned())
    }
}

/// A tag and the tags above it, nearest first (`a/b/c`, `a/b`, `a`).
fn tag_and_parents(tag: &str) -> impl Iterator<Item = String> + '_ {
    std::iter::successors(Some(tag), |t| t.rsplit_once('/').map(|(p, _)| p)).map(str::to_string)
}

/// Length in minutes of the plan windows; `None` for calendar periods.
fn window_minutes(w: AllocWindow) -> Option<u64> {
    match w {
        AllocWindow::FiveHour => Some(300),
        AllocWindow::Weekly => Some(10080),
        AllocWindow::Day | AllocWindow::Month => None,
    }
}

fn human_len(minutes: u64) -> &'static str {
    if minutes == 300 { "5 hours" } else { "7 days" }
}

/// The provider a node belongs to, where the node itself says.
fn node_provider(node: &NodeId) -> Option<Provider> {
    match node {
        NodeId::Account { provider, .. }
        | NodeId::Session { provider, .. }
        | NodeId::Misc { provider, .. } => Some(*provider),
        NodeId::Provider(p) => Some(*p),
        _ => None,
    }
}

/// The local calendar day or month containing `now`, as UTC bounds.
fn calendar_period(
    w: AllocWindow,
    now: DateTime<Utc>,
    tz_offset_secs: i32,
) -> (DateTime<Utc>, DateTime<Utc>) {
    let tz = FixedOffset::east_opt(tz_offset_secs)
        .unwrap_or_else(|| FixedOffset::east_opt(0).expect("utc"));
    let today = now.with_timezone(&tz).date_naive();
    let (first, next) = match w {
        AllocWindow::Month => {
            let first = today.with_day(1).expect("day 1");
            let next = if first.month() == 12 {
                NaiveDate::from_ymd_opt(first.year() + 1, 1, 1)
            } else {
                NaiveDate::from_ymd_opt(first.year(), first.month() + 1, 1)
            }
            .expect("valid month");
            (first, next)
        }
        _ => (today, today + chrono::Days::new(1)),
    };
    let utc = |d: NaiveDate| {
        tz.from_local_datetime(&d.and_hms_opt(0, 0, 0).expect("midnight"))
            .single()
            .expect("fixed offsets are unambiguous")
            .with_timezone(&Utc)
    };
    (utc(first), utc(next))
}

/// Compare a use with a limit in the same unit.
fn compare(used: f64, limit: f64) -> (Option<f64>, AllocState) {
    if limit <= 0.0 {
        // A zero limit: any use is over.
        return if used > 1e-9 {
            (None, AllocState::Over)
        } else {
            (Some(0.0), AllocState::Ok)
        };
    }
    let f = used / limit;
    let state = if f >= 1.0 {
        AllocState::Over
    } else if f >= WARN_AT {
        AllocState::Warn
    } else {
        AllocState::Ok
    };
    (Some(f), state)
}

/// `$12.30` / `14.2%`: the used amount in the limit's unit (`≈$` for a
/// misc estimate).
fn used_and_limit(s: &AllocationStatus) -> (String, String) {
    let approx = if s.percent_source == Some(PercentSource::Misc) {
        "≈"
    } else {
        ""
    };
    match s.allocation.limit {
        Limit::Usd(l) => (format!("{approx}${:.2}", s.used_usd), format!("${l:.2}")),
        Limit::Percent(l) => (
            s.used_percent
                .map_or_else(|| "?".into(), |u| format!("{u:.1}%")),
            format!("{l}%"),
        ),
    }
}

/// A one-line warning for a status that is not `ok`.
fn warning(s: &AllocationStatus) -> Option<String> {
    let a = &s.allocation;
    let (used, limit) = used_and_limit(s);
    let pct = s
        .fraction
        .map(|f| format!(" ({:.0}%)", f * 100.0))
        .unwrap_or_default();
    let name = s.labeled_node(a.node.to_string());
    Some(match s.state {
        AllocState::Ok => return None,
        AllocState::Over => format!(
            "{} is over its {} allocation: {used} of {limit}{pct}",
            name,
            a.window.label()
        ),
        AllocState::Warn => format!(
            "{} is close to its {} allocation: {used} of {limit}{pct}",
            name,
            a.window.label()
        ),
        AllocState::Unknown => format!(
            "{}'s {} allocation of {limit} cannot be checked: {}",
            name,
            a.window.label(),
            s.note
                .as_deref()
                .unwrap_or("usage is not comparable with the limit")
        ),
    })
}

#[cfg(test)]
#[path = "alloc_tests.rs"]
pub(crate) mod tests;
