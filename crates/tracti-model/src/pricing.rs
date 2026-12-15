//! API-equivalent prices in USD per million tokens, at the standard tier.

use crate::Provider;
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PriceRates {
    pub input: f64,
    /// An unpublished cache price falls back to input and marks the cost estimated.
    pub cache_write_short: Option<f64>,
    pub cache_write_long: Option<f64>,
    pub cache_read: Option<f64>,
    pub output: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LongContext {
    pub above_prompt_tokens: u64,
    #[serde(flatten)]
    pub rates: PriceRates,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PriceSource {
    Bundled,
    ModelsDev,
    Override,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PricingModel {
    #[serde(rename = "match")]
    pub patterns: Vec<String>,
    #[serde(flatten)]
    pub rates: PriceRates,
    /// Kept for existing consumers of `tracti pricing --json`.
    pub long_context_above: Option<u64>,
    pub long_context: Option<LongContext>,
    pub web_search_per_1k: f64,
    pub source: PriceSource,
    /// When this particular model was last accepted from models.dev.
    pub last_seen: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PricingFeed {
    pub url: String,
    pub auto_refresh: bool,
    pub last_attempt: Option<DateTime<Utc>>,
    pub last_success: Option<DateTime<Utc>>,
    /// IDs whose previous quote was kept after a partial provider update.
    #[serde(default)]
    pub retained_models: Vec<String>,
    pub error: Option<String>,
}

/// One bundled provider table with its catalog updates, or a local override.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PricingTable {
    pub provider: Provider,
    pub as_of: Option<String>,
    pub source: Option<String>,
    pub priced_from: Vec<Provider>,
    pub models: Vec<PricingModel>,
    pub feed: Option<PricingFeed>,
}
