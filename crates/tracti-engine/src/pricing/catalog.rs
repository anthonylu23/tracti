//! One local, normalized catalog per database. The cache, cost columns and
//! fingerprint change together. Imported and scanned events read the same
//! snapshot under their write lock, even in a long-lived second engine.

use super::models_dev::{self, Quote};
use super::{BUILTIN, FeedId, ModelPrice, PriceBook, Rates};
use crate::{Engine, PRICING_FP_KEY};
use anyhow::{Result, ensure};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use tracti_model::{PriceSource, PricingFeed, PricingModel, PricingTable, Provider};
use tracti_store::Tx;

const BASE: &str = "pricing:base:v1";
const CATALOG: &str = "pricing:models.dev:v2";
const LEASE: &str = "pricing:refresh_started_ms";

#[derive(Default, Serialize, Deserialize)]
struct Feed {
    last_attempt: Option<DateTime<Utc>>,
    last_success: Option<DateTime<Utc>>,
    error: Option<String>,
    prices: Prices,
}

type Catalog = BTreeMap<FeedId, Feed>;
type Prices = BTreeMap<String, Quote>;
type Download = Result<Prices, &'static str>;

// Bound retained IDs across refreshes as well as the number of terms in
// the efficiency query's SQL expression for prompt-size tiers.
fn within_limits(prices: &Prices) -> bool {
    prices.len() <= 2_048
        && prices
            .values()
            .filter_map(|p| p.long_context.as_ref().map(|t| t.above_prompt_tokens))
            .collect::<BTreeSet<_>>()
            .len()
            <= 64
}

/// What changed during a local pricing refresh. Network failures are per
/// provider and never prevent use of a previously accepted catalog.
#[derive(Debug, Default)]
pub struct PricePollReport {
    pub repriced: usize,
    pub errors: Vec<(Provider, &'static str)>,
}

impl Feed {
    fn due(&self, now: DateTime<Utc>) -> bool {
        let wait = if self.error.is_some() {
            TimeDelta::minutes(15)
        } else {
            TimeDelta::hours(24)
        };
        self.last_attempt.is_none_or(|t| t > now || now - t >= wait)
    }

    fn merge(
        &mut self,
        provider: Provider,
        mut prices: Prices,
        previous: &PriceBook,
    ) -> Result<(), &'static str> {
        // Omitted, unsupported or less complete models keep their last known
        // prices. A user's overrides never become part of the catalog.
        prices.retain(|id, price| {
            previous
                .lookup_in(provider, id)
                .is_none_or(|(_, old)| price.covers(old))
        });
        if prices.is_empty() {
            return Err("no-valid-prices");
        }
        let mut merged = self.prices.clone();
        merged.extend(prices);
        if !within_limits(&merged) {
            return Err("catalog-too-large");
        }
        self.prices = merged;
        Ok(())
    }

    fn status(&self, provider: FeedId, auto_refresh: bool) -> PricingFeed {
        PricingFeed {
            url: models_dev::url(provider),
            auto_refresh,
            last_attempt: self.last_attempt,
            last_success: self.last_success,
            retained_models: self
                .prices
                .iter()
                .filter(|(_, price)| Some(price.last_seen) != self.last_success)
                .map(|(id, _)| id.clone())
                .collect(),
            error: self.error.clone(),
        }
    }
}

fn preserves_cache(old: &Rates, new: &Rates) -> bool {
    (old.cache_read.is_none() || new.cache_read.is_some())
        && (old.cache_write_short.is_none() || new.cache_write_short.is_some())
        && (old.cache_write_long.is_none() || new.cache_write_long.is_some())
}

impl Quote {
    fn covers(&self, old: &ModelPrice) -> bool {
        preserves_cache(&old.rates, &self.rates)
            && old.long_context.as_ref().is_none_or(|tier| {
                self.long_context
                    .as_ref()
                    .is_some_and(|new| preserves_cache(&tier.rates, &new.rates))
            })
            && (old.web_search_per_1k.is_none() || self.web_search_per_1k.is_some())
    }

    fn model(&self, id: &str) -> ModelPrice {
        ModelPrice {
            patterns: vec![id.to_owned()],
            rates: self.rates,
            long_context: self.long_context.clone(),
            web_search_per_1k: self.web_search_per_1k,
        }
    }
}

impl PriceBook {
    pub(super) fn feed_id(&self, index: usize) -> Option<FeedId> {
        let &(id, _, _) = BUILTIN.get(index)?;
        // A read-only connection may see a v0.1.6 baseline with an override
        // in the slot now occupied by the OpenRouter table.
        if id == FeedId::OpenRouter
            && self.files[index].meta.source != Self::snapshot().files[index].meta.source
        {
            return None;
        }
        Some(id)
    }

    /// Replace matching IDs in the bundled tables only. In particular a
    /// change to Fable must not change its separately published Mythos alias.
    fn overlay(&self, catalog: &Catalog) -> Self {
        let mut book = self.clone();
        for (index, file) in book.files.iter_mut().enumerate().take(BUILTIN.len()) {
            let Some(feed) = self.feed_id(index).and_then(|id| catalog.get(&id)) else {
                continue;
            };
            for model in &mut file.models {
                model.patterns.retain(|id| !feed.prices.contains_key(id));
            }
            file.models.retain(|model| !model.patterns.is_empty());
            file.models
                .extend(feed.prices.iter().map(|(id, price)| price.model(id)));
        }
        book
    }

    fn tables(&self, catalog: &Catalog, auto_refresh: bool) -> Vec<PricingTable> {
        let empty = Feed::default();
        self.files
            .iter()
            .enumerate()
            .map(|(index, file)| {
                let meta = &file.meta;
                let id = self.feed_id(index);
                let user = id.is_none();
                let feed = id.and_then(|id| catalog.get(&id)).unwrap_or(&empty);
                let models = file
                    .models
                    .iter()
                    .filter_map(|model| {
                        let patterns: Vec<_> = self
                            .active_patterns(meta.provider, model)
                            .cloned()
                            .collect();
                        let seen = feed.prices.get(patterns.first()?).filter(|_| !user);
                        Some(PricingModel {
                            patterns,
                            rates: model.rates,
                            long_context_above: model
                                .long_context
                                .as_ref()
                                .map(|tier| tier.above_prompt_tokens),
                            long_context: model.long_context.clone(),
                            web_search_per_1k: model
                                .web_search_per_1k
                                .unwrap_or(meta.web_search_per_1k),
                            source: if user {
                                PriceSource::Override
                            } else if seen.is_some() {
                                PriceSource::ModelsDev
                            } else {
                                PriceSource::Bundled
                            },
                            last_seen: seen.map(|p| p.last_seen),
                        })
                    })
                    .collect();
                PricingTable {
                    provider: meta.provider,
                    as_of: meta.as_of.clone(),
                    source: meta.source.clone(),
                    priced_from: meta.priced_from.clone(),
                    models,
                    feed: id.map(|id| feed.status(id, auto_refresh)),
                }
            })
            .collect()
    }
}

impl Engine {
    /// The snapshot and overrides used to price the stored rows. A second
    /// client may have opened a newer build or reloaded its override file.
    /// Keep the normalized rules separate from downloaded prices so removing
    /// an override immediately restores the underlying feed.
    fn active_base(&self) -> Result<PriceBook> {
        let Some(raw) = self.store.meta_get(BASE)? else {
            // Read-only access to a database from before catalog support.
            return Ok(self.pricing.clone());
        };
        let files = serde_json::from_str(&raw)?;
        Ok(PriceBook { files })
    }

    fn catalog(&self) -> Result<Catalog> {
        let Some(raw) = self.store.meta_get(CATALOG)? else {
            return Ok(Catalog::new());
        };
        // Decode providers independently so an unreadable entry cannot
        // prevent opening the database or wipe the other providers' prices.
        let feeds: BTreeMap<String, serde_json::Value> =
            serde_json::from_str(&raw).unwrap_or_default();
        let mut catalog = Catalog::new();
        for (key, value) in feeds {
            let (Ok(provider), Ok(mut feed)) = (
                serde_json::from_value::<FeedId>(serde_json::Value::String(key)),
                serde_json::from_value::<Feed>(value),
            ) else {
                continue;
            };
            if !within_limits(&feed.prices) {
                continue;
            }
            feed.prices
                .retain(|id, quote| models_dev::valid_id(provider, id) && quote.valid());
            if !feed.prices.is_empty() || feed.error.is_some() {
                catalog.insert(provider, feed);
            }
        }
        Ok(catalog)
    }

    pub(crate) fn pricing_tables(&self) -> Result<Vec<PricingTable>> {
        let snapshot = self.store.conn().unchecked_transaction()?;
        let base = self.active_base()?;
        let catalog = self.catalog()?;
        snapshot.commit()?;
        Ok(base
            .overlay(&catalog)
            .tables(&catalog, self.config.pricing.auto_refresh))
    }

    /// Called inside a store transaction. Most batches need only the small
    /// fingerprint check, not another parse of the entire catalog.
    pub(crate) fn current_prices(&self) -> Result<Arc<PriceBook>> {
        let fp = self.store.meta_get(PRICING_FP_KEY)?.unwrap_or_default();
        let mut cached = self.active_pricing.borrow_mut();
        if let Some((key, book)) = &*cached
            && *key == fp
        {
            return Ok(book.clone());
        }
        let book = Arc::new(self.active_base()?.overlay(&self.catalog()?));
        *cached = Some((fp, book.clone()));
        Ok(book)
    }

    fn apply_prices(&self, tx: &Tx<'_>, book: &PriceBook, force: bool) -> Result<usize> {
        // v2 repairs rows previously priced by taking maxima of fragment costs.
        let fp = format!("v2:{}", book.fingerprint());
        if !force && self.store.meta_get(PRICING_FP_KEY)?.as_deref() == Some(&fp) {
            return Ok(0);
        }
        let count = tx.reprice(|provider, model, tokens| book.cost(provider, model, tokens))?;
        tx.meta_set(PRICING_FP_KEY, &fp)?;
        Ok(count)
    }

    /// Opening a writable engine selects the baseline for all connections.
    /// Persist only the parsed tables, never a path or the raw config file.
    pub(crate) fn reconcile_prices(&self) -> Result<()> {
        let base = serde_json::to_string(self.pricing.files())?;
        self.store.tx_shared(|tx| {
            let mut catalog = self.catalog()?;
            if self.store.meta_get(BASE)?.as_deref() != Some(&base) {
                // An upgraded snapshot can have more complete coverage than
                // entries accepted by an older build.
                for (&feed_id, feed) in &mut catalog {
                    feed.prices.retain(|id, quote| {
                        PriceBook::snapshot()
                            .lookup_in(feed_id.provider(), id)
                            .is_none_or(|(_, bundled)| quote.covers(bundled))
                    });
                }
                tx.meta_set(BASE, &base)?;
                tx.meta_set(CATALOG, &serde_json::to_string(&catalog)?)?;
            }
            self.apply_prices(tx, &self.pricing.overlay(&catalog), false)?;
            Ok(())
        })
    }

    pub(crate) fn reprice_active(&self) -> Result<usize> {
        self.store.tx_shared(|tx| {
            let book = self.active_base()?.overlay(&self.catalog()?);
            self.apply_prices(tx, &book, true)
        })
    }

    /// Check all public provider catalogs when due. Never called by
    /// opening an engine, a hook, an export or a remote read.
    pub fn poll_pricing(&self, force: bool) -> Result<PricePollReport> {
        self.poll_pricing_with(force, Utc::now(), models_dev::fetch)
    }

    pub(crate) fn poll_pricing_with(
        &self,
        force: bool,
        now: DateTime<Utc>,
        fetch: impl Fn(FeedId) -> Result<Vec<u8>, &'static str> + Sync,
    ) -> Result<PricePollReport> {
        if !force && !self.config.pricing.auto_refresh {
            return Ok(PricePollReport::default());
        }
        let stamp = now.timestamp_millis().to_string();
        let due = self.claim_refresh(force, now, &stamp)?;
        if due.is_empty() {
            return Ok(PricePollReport::default());
        }
        let results = download(due, now, &fetch);
        let report = self.publish_prices(results, now, &stamp);
        if report.is_err() {
            // Allow immediate retry after a failed transaction. On persistent
            // store failures, expiry of the lease still permits recovery.
            let _ = self.store.tx_shared(|tx| {
                if self.store.meta_get(LEASE)?.as_deref() == Some(&stamp) {
                    tx.meta_set(LEASE, "")?;
                }
                Ok(())
            });
        }
        report
    }

    fn claim_refresh(&self, force: bool, now: DateTime<Utc>, stamp: &str) -> Result<Vec<FeedId>> {
        self.store.tx_shared(|tx| {
            if let Some(start) = self
                .store
                .meta_get(LEASE)?
                .and_then(|s| s.parse::<i64>().ok())
                && (0..60_000).contains(&now.timestamp_millis().saturating_sub(start))
            {
                ensure!(!force, "a price refresh is already in progress");
                return Ok(Vec::new());
            }
            let catalog = self.catalog()?;
            let due: Vec<_> = BUILTIN
                .iter()
                .map(|&(id, _, _)| id)
                .filter(|p| force || catalog.get(p).is_none_or(|feed| feed.due(now)))
                .collect();
            if !due.is_empty() {
                tx.meta_set(LEASE, stamp)?;
            }
            Ok(due)
        })
    }

    fn publish_prices(
        &self,
        results: Vec<(FeedId, Download)>,
        now: DateTime<Utc>,
        stamp: &str,
    ) -> Result<PricePollReport> {
        self.store.tx_shared(|tx| {
            let mut report = PricePollReport::default();
            // A late response cannot undo a newer refresh.
            if self.store.meta_get(LEASE)?.as_deref() != Some(stamp) {
                return Ok(report);
            }
            let mut catalog = self.catalog()?;
            let base = self.active_base()?;
            let mut previous = base.overlay(&catalog);
            previous.files.truncate(BUILTIN.len());
            for (feed_id, result) in results {
                let feed = catalog.entry(feed_id).or_default();
                feed.last_attempt = Some(now);
                match result.and_then(|prices| feed.merge(feed_id.provider(), prices, &previous)) {
                    Ok(()) => {
                        feed.last_success = Some(now);
                        feed.error = None;
                    }
                    Err(error) => {
                        feed.error = Some(error.to_owned());
                        report.errors.push((feed_id.provider(), error));
                    }
                }
            }
            tx.meta_set(CATALOG, &serde_json::to_string(&catalog)?)?;
            tx.meta_set(LEASE, "")?;
            report.repriced = self.apply_prices(tx, &base.overlay(&catalog), false)?;
            Ok(report)
        })
    }
}

/// No database locks are held during network access or response parsing.
fn download(
    due: Vec<FeedId>,
    now: DateTime<Utc>,
    fetch: &(impl Fn(FeedId) -> Result<Vec<u8>, &'static str> + Sync),
) -> Vec<(FeedId, Download)> {
    std::thread::scope(|scope| {
        let workers: Vec<_> = due
            .into_iter()
            .map(|p| {
                let task = std::thread::Builder::new().spawn_scoped(scope, move || {
                    fetch(p).and_then(|bytes| models_dev::parse(p, &bytes, now))
                });
                (p, task)
            })
            .collect();
        workers
            .into_iter()
            .map(|(p, task)| {
                let result = task
                    .ok()
                    .and_then(|task| task.join().ok())
                    .unwrap_or(Err("unavailable"));
                (p, result)
            })
            .collect()
    })
}
