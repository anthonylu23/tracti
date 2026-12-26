//! Efficiency stats: cache use, subagent share, model mix.
//!
//! One store aggregate, grouped by the requested dimensions plus provider,
//! model, session kind and long-context tier, folded here into rows. Cost is
//! the stored (repriced) cost, so rows agree with `usage`; cache savings are
//! computed from the price book, per model and tier.

use crate::Engine;
use crate::pricing::{PriceBook, Rates};
use crate::views::validate_filter;
use std::collections::{BTreeMap, HashMap};
use tracti_model::api::ApiResult;
use tracti_model::{
    ApiError, Cost, Dim, EfficiencyQuery, EfficiencyRow, EfficiencyTable, ModelShare, Provider,
    TokenCounts,
};
use tracti_store::efficiency::EfficiencyGroup;

/// Every distinct long-context threshold in the price book, ascending.
fn thresholds(book: &PriceBook) -> Vec<u64> {
    let mut v: Vec<u64> = book
        .files()
        .iter()
        .flat_map(|f| f.models.iter())
        .filter_map(|m| m.long_context.as_ref().map(|lc| lc.above_prompt_tokens))
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// The rates that applied to a group's requests: the long-context rates
/// when the prompts exceeded the model's threshold.
fn rates_for<'a>(
    book: &'a PriceBook,
    provider: Provider,
    model: &str,
    tier: usize,
    thresholds: &[u64],
) -> Option<&'a Rates> {
    let (_, price) = book.lookup(provider, model)?;
    Some(match &price.long_context {
        Some(lc) => {
            // `tier` counts the thresholds the prompts exceed (ascending).
            let idx = thresholds.binary_search(&lc.above_prompt_tokens).ok()?;
            if tier > idx { &lc.rates } else { &price.rates }
        }
        None => &price.rates,
    })
}

/// Uncached cost of the cached and cache-written prompt tokens minus their
/// actual cost. A missing cache rate is billed at the input rate, so it
/// saves nothing.
fn savings(r: &Rates, t: &TokenCounts) -> f64 {
    let diff = |n: u64, rate: Option<f64>| n as f64 * (r.input - rate.unwrap_or(r.input)) / 1e6;
    diff(t.cache_read, r.cache_read)
        + diff(t.cache_write_short, r.cache_write_short)
        + diff(t.cache_write_long, r.cache_write_long)
}

#[derive(Default)]
struct Acc {
    tokens: TokenCounts,
    cost: Cost,
    requests: u64,
    unpriced: u64,
    estimated: u64,
    savings: f64,
    child_cost: f64,
    models: HashMap<String, f64>,
}

impl Acc {
    fn add(&mut self, g: &EfficiencyGroup, saved: f64) {
        self.tokens += g.tokens;
        self.cost += g.cost;
        self.requests += g.requests;
        self.unpriced += g.unpriced_requests;
        self.estimated += g.estimated_requests;
        self.savings += saved;
        let c = g.cost.total();
        if g.child {
            self.child_cost += c;
        }
        *self.models.entry(g.model.clone()).or_default() += c;
    }

    fn row(self, key: BTreeMap<Dim, String>) -> EfficiencyRow {
        let total = self.cost.total();
        let share = |c: f64| if total > 0.0 { c / total } else { 0.0 };
        let mut models: Vec<ModelShare> = self
            .models
            .into_iter()
            .map(|(model, cost_usd)| ModelShare {
                share: share(cost_usd),
                model,
                cost_usd,
            })
            .collect();
        models.sort_by(|a, b| {
            b.cost_usd
                .total_cmp(&a.cost_usd)
                .then_with(|| a.model.cmp(&b.model))
        });
        let prompt = self.tokens.prompt();
        EfficiencyRow {
            key,
            tokens: self.tokens,
            cost: self.cost,
            requests: self.requests,
            unpriced_requests: self.unpriced,
            estimated_requests: self.estimated,
            cache_hit_ratio: self.tokens.cache_hit_ratio(),
            cache_savings_usd: self.savings,
            subagent_cost_share: (total > 0.0).then_some(self.child_cost / total),
            output_ratio: (prompt > 0).then_some(self.tokens.output as f64 / prompt as f64),
            models,
        }
    }
}

impl Engine {
    pub(crate) fn efficiency_impl(&self, q: &EfficiencyQuery) -> ApiResult<EfficiencyTable> {
        if q.group_by.contains(&Dim::Model) {
            return Err(ApiError::invalid(
                "efficiency cannot be grouped by model: each row reports its model mix instead",
            ));
        }
        if q.group_by.contains(&Dim::Tag) {
            return Err(ApiError::invalid(
                "efficiency cannot be grouped by tag (a request counts under each of its tags): filter by tag:<t> instead",
            ));
        }
        validate_filter(&q.filter)?;
        let mut dims = q.group_by.clone();
        let mut seen = Vec::new();
        dims.retain(|d| {
            let fresh = !seen.contains(d);
            seen.push(*d);
            fresh
        });
        let query = EfficiencyQuery {
            group_by: dims,
            ..q.clone()
        };
        // Keep prices and stored costs in the same read snapshot even if
        // another connection publishes a new catalog during this query.
        let snapshot = self
            .store
            .conn()
            .unchecked_transaction()
            .map_err(ApiError::internal)?;
        let pricing = self.current_prices().map_err(ApiError::internal)?;
        let tiers = thresholds(&pricing);
        let groups = self
            .store
            .efficiency_groups(&query, &tiers)
            .map_err(|e| ApiError::internal(format!("{e:#}")))?;

        snapshot.commit().map_err(ApiError::internal)?;

        let mut rows: BTreeMap<Vec<String>, Acc> = BTreeMap::new();
        let mut total = Acc::default();
        for g in &groups {
            let saved = rates_for(&pricing, g.provider, &g.model, g.tier, &tiers)
                .map_or(0.0, |r| savings(r, &g.tokens));
            rows.entry(g.key.clone()).or_default().add(g, saved);
            total.add(g, saved);
        }
        let mut rows: Vec<EfficiencyRow> = rows
            .into_iter()
            .map(|(k, acc)| acc.row(query.group_by.iter().copied().zip(k).collect()))
            .collect();
        rows.sort_by(|a, b| {
            b.cost
                .total()
                .total_cmp(&a.cost.total())
                .then_with(|| b.requests.cmp(&a.requests))
                .then_with(|| a.key.cmp(&b.key))
        });
        if let Some(limit) = query.limit {
            rows.truncate(limit);
        }
        Ok(EfficiencyTable {
            query: q.clone(),
            rows,
            total: total.row(BTreeMap::new()),
        })
    }
}

#[cfg(test)]
mod tests;
