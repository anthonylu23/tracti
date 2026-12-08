//! The aggregate behind efficiency stats: usage grouped by the requested
//! dimensions plus model, session kind and long-context tier, so the engine
//! can fold model mix, subagent share and cache savings in one pass.

use crate::usage::{SUMS, cost_at, dim_expr, from_clause, tokens_at, where_clause};
use crate::{Store, parse_provider};
use anyhow::Result;
use tracti_model::{Cost, Dim, EfficiencyQuery, Provider, TokenCounts};

/// One (dims, provider, model, child, tier) group.
#[derive(Debug, Clone, PartialEq)]
pub struct EfficiencyGroup {
    /// Values of the query's `group_by` dimensions, in order.
    pub key: Vec<String>,
    pub provider: Provider,
    pub model: String,
    /// Usage of subagent and continuation sessions.
    pub child: bool,
    /// How many of the given prompt-size thresholds the requests' prompts
    /// exceed (requests are grouped so this is exact per request).
    pub tier: usize,
    pub tokens: TokenCounts,
    pub cost: Cost,
    pub requests: u64,
    pub unpriced_requests: u64,
    pub estimated_requests: u64,
}

/// A session is a child when it is a subagent or continuation (as in
/// `Store::all_sessions`: any session with a parent counts).
const CHILD: &str = "CASE WHEN s.kind IN ('subagent', 'continuation') OR s.parent_session_id IS NOT NULL THEN 1 ELSE 0 END";

impl Store {
    /// Usage grouped by `q.group_by` (`Dim::Model` is not allowed: model is
    /// always part of the grouping), provider, model, child flag and prompt
    /// tier. `thresholds` are the long-context prompt sizes of the price
    /// book; the tier counts how many of them a request's prompt exceeds.
    pub fn efficiency_groups(
        &self,
        q: &EfficiencyQuery,
        thresholds: &[u64],
    ) -> Result<Vec<EfficiencyGroup>> {
        anyhow::ensure!(
            !q.group_by.contains(&Dim::Model),
            "model is not a grouping dimension here"
        );
        let mut params = Vec::new();
        let wh = where_clause(q.from, q.to, &q.filter, &mut params)?;
        let from = from_clause(&q.filter, &q.group_by, &mut params);
        let prompt = "(e.input + e.cache_read + e.cache_write_short + e.cache_write_long)";
        let tier = if thresholds.is_empty() {
            "0".to_string()
        } else {
            thresholds
                .iter()
                .map(|t| format!("({prompt} > {t})"))
                .collect::<Vec<_>>()
                .join(" + ")
        };
        let mut keys: Vec<String> = q
            .group_by
            .iter()
            .map(|d| dim_expr(*d).to_string())
            .collect();
        keys.extend([
            "e.provider".to_string(),
            "e.model".to_string(),
            CHILD.to_string(),
            tier,
        ]);
        let group = (1..=keys.len())
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT {}, {SUMS} {from} WHERE {wh} GROUP BY {group}",
            keys.join(", ")
        );
        let n = q.group_by.len();
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |r| {
            let key = (0..n)
                .map(|i| r.get::<_, String>(i))
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let a = n + 4;
            let estimated = r.get::<_, i64>(a + 15)? as u64;
            let mut cost = cost_at(r, a + 7)?;
            cost.estimated = estimated > 0;
            Ok(EfficiencyGroup {
                key,
                provider: parse_provider(&r.get::<_, String>(n)?),
                model: r.get(n + 1)?,
                child: r.get::<_, i64>(n + 2)? != 0,
                tier: r.get::<_, i64>(n + 3)? as usize,
                tokens: tokens_at(r, a)?,
                cost,
                requests: r.get::<_, i64>(a + 12)? as u64,
                unpriced_requests: r.get::<_, i64>(a + 13)? as u64,
                estimated_requests: estimated,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}
