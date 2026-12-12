//! Read queries over usage events and sessions.

use crate::{Store, from_ms, ms, parse_provider};
use anyhow::{Result, bail};
use rusqlite::Row;
use rusqlite::types::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use tracti_model::{
    Bucket, Cost, Dim, NodeId, Project, Provider, Session, SessionKind, TokenCounts, UsageQuery,
    UsageRow, UsageTable,
};

pub(crate) fn tokens_at(r: &Row<'_>, i: usize) -> rusqlite::Result<TokenCounts> {
    Ok(TokenCounts {
        input: r.get::<_, i64>(i)? as u64,
        cache_read: r.get::<_, i64>(i + 1)? as u64,
        cache_write_short: r.get::<_, i64>(i + 2)? as u64,
        cache_write_long: r.get::<_, i64>(i + 3)? as u64,
        output: r.get::<_, i64>(i + 4)? as u64,
        reasoning: r.get::<_, i64>(i + 5)? as u64,
        web_search_requests: r.get::<_, i64>(i + 6)? as u64,
    })
}

pub(crate) fn cost_at(r: &Row<'_>, i: usize) -> rusqlite::Result<Cost> {
    Ok(Cost {
        input: r.get(i)?,
        cache_read: r.get(i + 1)?,
        cache_write: r.get(i + 2)?,
        output: r.get(i + 3)?,
        other: r.get(i + 4)?,
        estimated: false,
    })
}

/// SUM columns, in the order `tokens_at` + `cost_at` + requests + unpriced + max ts + estimated read them.
pub(crate) const SUMS: &str = "IFNULL(SUM(e.input),0), IFNULL(SUM(e.cache_read),0), IFNULL(SUM(e.cache_write_short),0),
    IFNULL(SUM(e.cache_write_long),0), IFNULL(SUM(e.output),0), IFNULL(SUM(e.reasoning),0), IFNULL(SUM(e.web_search),0),
    IFNULL(SUM(e.cost_input),0), IFNULL(SUM(e.cost_cache_read),0), IFNULL(SUM(e.cost_cache_write),0),
    IFNULL(SUM(e.cost_output),0), IFNULL(SUM(e.cost_other),0),
    COUNT(e.key), IFNULL(SUM(1 - e.priced),0), MAX(e.ts), IFNULL(SUM(e.cost_estimated),0)";

/// Distinct top-level sessions: a session with its subagents and
/// continuations counts once, as the `session` dimension groups them.
const SESSIONS: &str =
    "COUNT(DISTINCT e.provider || ':' || IFNULL(s.root_session_id, e.session_id))";

/// Usage joins its session, and takes its project from the session's root
/// (a subagent counts toward the project of the session that spawned it).
pub(crate) const FROM: &str = "FROM usage_events e
    LEFT JOIN sessions s ON s.provider = e.provider AND s.session_id = e.session_id
    LEFT JOIN sessions r ON r.provider = s.provider AND r.session_id = IFNULL(s.root_session_id, s.session_id)
    LEFT JOIN project_map pm ON pm.machine = r.machine AND pm.cwd = IFNULL(r.cwd, s.cwd)";

/// The *launch in effect* of each event, as `li`: of the launches of the
/// event's session (else, when it has none, of its root session's), the
/// latest at or before the event, else the earliest. Each launch covers
/// `[eff_from, eff_to)`: from its start (the earliest from the beginning
/// of time) to the next launch of the same session. Joined only when a
/// query groups or filters by tag or pane.
const LAUNCH_JOIN: &str = "
    LEFT JOIN (SELECT provider, session_id, started_at, rex_block,
          CASE WHEN LAG(started_at) OVER w IS NULL THEN -9223372036854775807 ELSE started_at END AS eff_from,
          IFNULL(LEAD(started_at) OVER w, 9223372036854775807) AS eff_to
        FROM session_launches
        WINDOW w AS (PARTITION BY provider, session_id ORDER BY started_at)) li
      ON li.provider = e.provider
     AND li.session_id = CASE WHEN EXISTS (SELECT 1 FROM session_launches x
                                           WHERE x.provider = e.provider AND x.session_id = e.session_id)
                              THEN e.session_id ELSE IFNULL(s.root_session_id, e.session_id) END
     AND e.ts >= li.eff_from AND e.ts < li.eff_to";

/// Value used for usage whose project could not be resolved.
pub const UNASSIGNED: &str = "unassigned";

pub(crate) fn dim_expr(d: Dim) -> &'static str {
    match d {
        Dim::Provider => "e.provider",
        // Reserve "unknown" for NULL. Escape a literal ID with that name,
        // including the escape prefix itself so the mapping is reversible.
        Dim::Account => "CASE WHEN e.account_id IS NULL THEN 'unknown'
            WHEN e.account_id = 'unknown' OR e.account_id GLOB '=*' THEN '=' || e.account_id ELSE e.account_id END",
        Dim::Machine => "e.machine",
        Dim::Project => "IFNULL(pm.project_id, 'unassigned')",
        // The root session: a session's row includes its subagents and
        // continuations, as the project dimension and the tree attribute them.
        Dim::Session => "IFNULL(s.root_session_id, e.session_id)",
        Dim::Model => "e.model",
        Dim::Branch => "IFNULL(s.git_branch, '')",
        // One row per tag of the launch in effect (see `from_clause`).
        Dim::Tag => "IFNULL(lt.tag, '')",
        Dim::Pane => "IFNULL(li.rex_block, '')",
    }
}

/// `col` is `tag` or a tag below it (`team/lane-3` under `team`), as
/// [`tracti_model::tag_matches`]: a range on the binary collation (`/` and
/// `0` are adjacent), so case-sensitive and needing no LIKE escapes.
fn tag_match(col: &str, tag: &str, params: &mut Vec<Value>) -> String {
    let mut p = |v: String| {
        params.push(Value::Text(v));
        format!("?{}", params.len())
    };
    let (exact, lo, hi) = (
        p(tag.to_string()),
        p(format!("{tag}/")),
        p(format!("{tag}0")),
    );
    format!("({col} = {exact} OR ({col} > {lo} AND {col} < {hi}))")
}

/// Whether a query must join the launch in effect.
pub(crate) fn needs_launch(filter: &[NodeId], dims: &[Dim]) -> bool {
    dims.iter().any(|d| matches!(d, Dim::Tag | Dim::Pane))
        || filter
            .iter()
            .any(|n| matches!(n, NodeId::Tag(_) | NodeId::Pane(_)))
}

/// The FROM clause for a query grouping by `dims` and filtering by
/// `filter`: [`FROM`], plus the launch in effect when tags or panes are
/// involved, plus one row per tag when grouping by tag (restricted to the
/// filter's tags, if any).
pub(crate) fn from_clause(filter: &[NodeId], dims: &[Dim], params: &mut Vec<Value>) -> String {
    let mut from = FROM.to_string();
    if !needs_launch(filter, dims) {
        return from;
    }
    from.push_str(LAUNCH_JOIN);
    if dims.contains(&Dim::Tag) {
        from.push_str(
            "
    LEFT JOIN launch_tags lt ON lt.provider = li.provider AND lt.session_id = li.session_id
     AND lt.started_at = li.started_at",
        );
        let tags: Vec<String> = filter
            .iter()
            .filter_map(|n| match n {
                NodeId::Tag(t) => Some(tag_match("lt.tag", t, params)),
                _ => None,
            })
            .collect();
        if !tags.is_empty() {
            from.push_str(&format!(" AND ({})", tags.join(" OR ")));
        }
    }
    from
}

/// WHERE clause for a time range plus node filters: OR within a kind, AND across kinds.
pub(crate) fn where_clause(
    from: Option<chrono::DateTime<chrono::Utc>>,
    to: Option<chrono::DateTime<chrono::Utc>>,
    filter: &[NodeId],
    params: &mut Vec<Value>,
) -> Result<String> {
    let mut clauses = vec!["1 = 1".to_string()];
    if let Some(f) = from {
        params.push(Value::Integer(ms(f)));
        clauses.push(format!("e.ts >= ?{}", params.len()));
    }
    if let Some(t) = to {
        params.push(Value::Integer(ms(t)));
        clauses.push(format!("e.ts < ?{}", params.len()));
    }
    let mut by_kind: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
    for node in filter {
        if let NodeId::Tag(t) = node {
            // Any tag of the launch in effect.
            let m = tag_match("t.tag", t, params);
            by_kind.entry(node.kind()).or_default().push(format!(
                "EXISTS (SELECT 1 FROM launch_tags t WHERE t.provider = li.provider
                   AND t.session_id = li.session_id AND t.started_at = li.started_at AND {m})"
            ));
            continue;
        }
        let mut p = |v: String| {
            params.push(Value::Text(v));
            format!("?{}", params.len())
        };
        let clause = match node {
            NodeId::Account {
                provider,
                account_id,
            } => {
                let provider = p(provider.to_string());
                match tracti_model::ids::account_id(account_id) {
                    None => format!("(e.provider = {provider} AND e.account_id IS NULL)"),
                    Some(id) => format!(
                        "(e.provider = {provider} AND e.account_id = {})",
                        p(id.to_owned())
                    ),
                }
            }
            NodeId::Project(id) if id == UNASSIGNED => "pm.project_id IS NULL".to_string(),
            NodeId::Project(id) => format!("pm.project_id = {}", p(id.clone())),
            NodeId::Machine(m) => format!("e.machine = {}", p(m.clone())),
            NodeId::Provider(pr) => format!("e.provider = {}", p(pr.to_string())),
            NodeId::Model(m) => format!("e.model = {}", p(m.clone())),
            NodeId::Session {
                provider,
                session_id,
            } => {
                // The session and all its descendants (subagents, continuations).
                let (pp, ps) = (p(provider.to_string()), p(session_id.clone()));
                format!(
                    "(e.provider, e.session_id) IN (WITH RECURSIVE d(p, s) AS (SELECT {pp}, {ps}
                       UNION SELECT c.provider, c.session_id FROM sessions c JOIN d ON c.provider = d.p AND c.parent_session_id = d.s)
                     SELECT p, s FROM d)"
                )
            }
            NodeId::Pane(b) => format!("li.rex_block = {}", p(b.clone())),
            NodeId::Tag(_) => unreachable!("handled above"),
            NodeId::Misc { .. } => {
                bail!(
                    "misc is an estimate from plan meters without per-request rows, so usage cannot be filtered by it: use `tracti tree` or `tracti misc`"
                )
            }
        };
        by_kind.entry(node.kind()).or_default().push(clause);
    }
    for (_, alts) in by_kind {
        clauses.push(format!("({})", alts.join(" OR ")));
    }
    Ok(clauses.join(" AND "))
}

fn bucket_expr(b: Bucket, tz_offset_secs: i32) -> String {
    let off = tz_offset_secs as i64 * 1000;
    let day = 86_400_000i64;
    match b {
        Bucket::Hour => "((e.ts / 3600000) * 3600000)".to_string(),
        Bucket::Day => format!("(((e.ts + {off}) / {day}) * {day} - {off})"),
        // 1970-01-01 was a Thursday; shift so weeks start on Monday.
        Bucket::Week => format!("(((((e.ts + {off}) / {day}) + 3) / 7 * 7 - 3) * {day} - {off})"),
    }
}

struct Agg {
    tokens: TokenCounts,
    cost: Cost,
    requests: u64,
    unpriced: u64,
    estimated: u64,
    last_ts: Option<i64>,
}

fn agg_at(r: &Row<'_>, i: usize) -> rusqlite::Result<Agg> {
    let estimated = r.get::<_, i64>(i + 15)? as u64;
    let mut cost = cost_at(r, i + 7)?;
    cost.estimated = estimated > 0;
    Ok(Agg {
        tokens: tokens_at(r, i)?,
        cost,
        requests: r.get::<_, i64>(i + 12)? as u64,
        unpriced: r.get::<_, i64>(i + 13)? as u64,
        estimated,
        last_ts: r.get(i + 14)?,
    })
}

impl Store {
    /// Grouped, filtered, optionally bucketed usage.
    pub fn usage(&self, q: &UsageQuery) -> Result<UsageTable> {
        let mut params = Vec::new();
        let wh = where_clause(q.from, q.to, &q.filter, &mut params)?;
        let from = from_clause(&q.filter, &q.group_by, &mut params);
        let mut keys: Vec<String> = q
            .group_by
            .iter()
            .map(|d| dim_expr(*d).to_string())
            .collect();
        if let Some(b) = q.bucket {
            keys.push(bucket_expr(b, q.tz_offset_secs));
        }
        let select_keys = if keys.is_empty() {
            String::new()
        } else {
            format!("{}, ", keys.join(", "))
        };
        let group = if keys.is_empty() {
            String::new()
        } else {
            format!(
                "GROUP BY {}",
                (1..=keys.len())
                    .map(|i| i.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let sql = format!("SELECT {select_keys}{SUMS}, {SESSIONS} {from} WHERE {wh} {group}");
        let mut stmt = self.conn.prepare(&sql)?;
        let ndims = q.group_by.len();
        let has_bucket = q.bucket.is_some();
        let mut rows: Vec<UsageRow> = stmt
            .query_map(rusqlite::params_from_iter(params.iter()), |r| {
                let mut key = BTreeMap::new();
                for (i, d) in q.group_by.iter().enumerate() {
                    key.insert(*d, r.get::<_, String>(i)?);
                }
                let bucket_start = if has_bucket {
                    Some(from_ms(r.get(ndims)?))
                } else {
                    None
                };
                let at = ndims + has_bucket as usize;
                let a = agg_at(r, at)?;
                Ok(UsageRow {
                    sessions: r.get::<_, i64>(at + 16)? as u64,
                    key,
                    bucket_start,
                    tokens: a.tokens,
                    cost: a.cost,
                    requests: a.requests,
                    unpriced_requests: a.unpriced,
                    estimated_requests: a.estimated,
                    last_at: a.last_ts.map(from_ms),
                })
            })?
            .collect::<Result<_, _>>()?;
        rows.retain(|r| r.requests > 0);
        rows.sort_by(|a, b| {
            a.bucket_start
                .cmp(&b.bucket_start)
                .then(b.cost.total().total_cmp(&a.cost.total()))
                .then(a.key.cmp(&b.key))
        });
        let total = if q.group_by.contains(&Dim::Tag) {
            // Rows count a request under each of its tags: total it once.
            self.usage(&UsageQuery {
                group_by: Vec::new(),
                bucket: None,
                limit: None,
                ..q.clone()
            })?
            .total
        } else {
            rows.iter().fold(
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
                },
                |mut t, r| {
                    t.tokens += r.tokens;
                    t.cost += r.cost;
                    t.requests += r.requests;
                    t.unpriced_requests += r.unpriced_requests;
                    t.estimated_requests += r.estimated_requests;
                    t.last_at = t.last_at.max(r.last_at);
                    t
                },
            )
        };
        let mut total = total;
        if !keys.is_empty() && !q.group_by.contains(&Dim::Tag) {
            // Rows can share a session: count the total's distinct.
            total.sessions = self.conn.query_row(
                &format!("SELECT {SESSIONS} {from} WHERE {wh}"),
                rusqlite::params_from_iter(params.iter()),
                |r| r.get::<_, i64>(0),
            )? as u64;
        } else if keys.is_empty() {
            total.sessions = rows.first().map_or(0, |r| r.sessions);
        }
        if let Some(limit) = q.limit {
            rows.truncate(limit);
        }
        // Labels of the panes shown or filtered by.
        let mut blocks: BTreeSet<&str> = q
            .filter
            .iter()
            .filter_map(|n| match n {
                NodeId::Pane(b) => Some(b.as_str()),
                _ => None,
            })
            .collect();
        if q.group_by.contains(&Dim::Pane) {
            blocks.extend(
                rows.iter()
                    .filter_map(|r| r.key.get(&Dim::Pane).map(String::as_str)),
            );
        }
        let panes = if blocks.is_empty() {
            Vec::new()
        } else {
            self.panes()?
                .into_iter()
                .filter(|p| blocks.contains(p.block.as_str()))
                .collect()
        };
        Ok(UsageTable {
            query: q.clone(),
            rows,
            total,
            panes,
        })
    }

    /// Every session's metadata (with zero totals), joined to its project.
    pub fn all_sessions(&self) -> Result<Vec<Session>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.provider, s.session_id, s.kind, s.parent_session_id, s.agent_name, s.account_id, s.machine,
                    s.cwd, pm.project_id, s.git_branch, s.title, s.first_ts, s.last_ts, s.reported_cost_usd
             FROM sessions s
             LEFT JOIN sessions r ON r.provider = s.provider AND r.session_id = IFNULL(s.root_session_id, s.session_id)
             LEFT JOIN project_map pm ON pm.machine = r.machine AND pm.cwd = IFNULL(r.cwd, s.cwd)",
        )?;
        let rows = stmt.query_map([], |r| {
            let kind: Option<String> = r.get(2)?;
            let parent: Option<String> = r.get(3)?;
            Ok(Session {
                provider: parse_provider(&r.get::<_, String>(0)?),
                session_id: r.get(1)?,
                kind: match kind.as_deref() {
                    Some("subagent") => SessionKind::Subagent,
                    Some("continuation") => SessionKind::Continuation,
                    _ if parent.is_some() => SessionKind::Continuation,
                    _ => SessionKind::Main,
                },
                parent_session_id: parent,
                agent_name: r.get(4)?,
                account_id: r.get(5)?,
                machine: r.get(6)?,
                cwd: r.get(7)?,
                project_id: r.get(8)?,
                git_branch: r.get(9)?,
                title: r.get(10)?,
                models: Vec::new(),
                started_at: r.get::<_, Option<i64>>(11)?.map(from_ms),
                last_at: r.get::<_, Option<i64>>(12)?.map(from_ms),
                tokens: TokenCounts::default(),
                cost: Cost::default(),
                reported_cost_usd: r.get(13)?,
                launches: Vec::new(),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Each session's own usage (excluding children) within a range and filter.
    pub fn session_totals(
        &self,
        from: Option<chrono::DateTime<chrono::Utc>>,
        to: Option<chrono::DateTime<chrono::Utc>>,
        filter: &[NodeId],
    ) -> Result<SessionMap> {
        let mut totals = HashMap::new();
        self.group_sessions(from, to, filter, false, |key, _, t| {
            totals.insert(key, t);
        })?;
        Ok(totals)
    }

    /// One subtree per account. A session can span more than one login.
    pub fn sessions_by_account(
        &self,
        from: Option<chrono::DateTime<chrono::Utc>>,
        to: Option<chrono::DateTime<chrono::Utc>>,
        filter: &[NodeId],
    ) -> Result<HashMap<(Provider, String), SessionMap>> {
        let mut groups = HashMap::new();
        self.group_sessions(from, to, filter, true, |key, account, t| {
            groups
                .entry((key.0, account))
                .or_insert_with(HashMap::new)
                .insert(key, t);
        })?;
        Ok(groups)
    }

    fn group_sessions(
        &self,
        from: Option<chrono::DateTime<chrono::Utc>>,
        to: Option<chrono::DateTime<chrono::Utc>>,
        filter: &[NodeId],
        by_account: bool,
        mut push: impl FnMut((Provider, String), String, SessionTotals),
    ) -> Result<()> {
        let mut params = Vec::new();
        let wh = where_clause(from, to, filter, &mut params)?;
        let from = from_clause(filter, &[], &mut params);
        let account = if by_account {
            dim_expr(Dim::Account)
        } else {
            "''"
        };
        let split = if by_account { ", 4" } else { "" };
        let sql = format!(
            "SELECT e.provider, e.session_id, group_concat(DISTINCT e.model), {account}, {SUMS}
             {from} WHERE {wh} GROUP BY e.provider, e.session_id{split}"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |r| {
            let models: Option<String> = r.get(2)?;
            let a = agg_at(r, 4)?;
            Ok((
                (
                    parse_provider(&r.get::<_, String>(0)?),
                    r.get::<_, String>(1)?,
                ),
                r.get::<_, String>(3)?,
                SessionTotals {
                    tokens: a.tokens,
                    cost: a.cost,
                    requests: a.requests,
                    unpriced_requests: a.unpriced,
                    models: models
                        .map(|m| m.split(',').map(str::to_string).collect())
                        .unwrap_or_default(),
                    last_at: a.last_ts.map(from_ms),
                },
            ))
        })?;
        for row in rows {
            let (key, account, totals) = row?;
            push(key, account, totals);
        }
        Ok(())
    }

    pub fn projects(&self) -> Result<Vec<Project>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, name, root, remote FROM projects ORDER BY name")?;
        let rows = stmt.query_map([], |r| {
            Ok(Project {
                id: r.get(0)?,
                name: r.get(1)?,
                root: r.get(2)?,
                remote: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}

pub type SessionMap = HashMap<(Provider, String), SessionTotals>;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionTotals {
    pub tokens: TokenCounts,
    pub cost: Cost,
    pub requests: u64,
    pub unpriced_requests: u64,
    pub models: Vec<String>,
    pub last_at: Option<chrono::DateTime<chrono::Utc>>,
}
