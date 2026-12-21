//! The small subset of models.dev v2 that maps to standard text generation.
//! Never deserialize a network response as a Tracti price file: a provider
//! can supply exact model IDs and rates, never patterns or routing rules.

use super::{LongContext, Rates};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::Duration;
use tracti_model::Provider;

// Catalogs have independent retry clocks even when they price the same
// tool. Keep the original cache keys for databases written by v0.1.6.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) enum FeedId {
    #[serde(rename = "claude")]
    Anthropic,
    #[serde(rename = "codex")]
    OpenAi,
    #[serde(rename = "antigravity")]
    Google,
    #[serde(rename = "openrouter")]
    OpenRouter,
}

impl FeedId {
    pub(super) fn provider(self) -> Provider {
        match self {
            Self::Anthropic => Provider::Claude,
            Self::OpenAi | Self::OpenRouter => Provider::Codex,
            Self::Google => Provider::Antigravity,
        }
    }
}

pub(super) fn url(provider: FeedId) -> String {
    format!(
        "https://models.dev/experimental/v2.0/providers/{}.json",
        name(provider)
    )
}

fn name(provider: FeedId) -> &'static str {
    match provider {
        FeedId::Anthropic => "anthropic",
        FeedId::OpenAi => "openai",
        FeedId::Google => "google",
        FeedId::OpenRouter => "openrouter",
    }
}

/// What the server sent for one catalog.
pub(crate) enum Fetched {
    /// The catalog still matches the ETag sent with the request.
    Unchanged,
    Body {
        data: Vec<u8>,
        etag: Option<String>,
    },
}

/// Download a catalog, or learn that it still matches `etag`.
pub(super) fn fetch(provider: FeedId, etag: Option<&str>) -> Result<Fetched, &'static str> {
    let mut request = ureq::get(url(provider));
    if let Some(etag) = etag {
        request = request.header("If-None-Match", etag);
    }
    let mut response = request
        .config()
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(5)))
        .user_agent("tracti")
        .build()
        .call()
        .map_err(|_| "unavailable")?;
    if response.status() == 304 && etag.is_some() {
        return Ok(Fetched::Unchanged);
    }
    if response.status() != 200 {
        return Err("unavailable");
    }
    let etag = response
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .filter(|v| v.len() <= 256)
        .map(str::to_owned);
    let data = response
        .body_mut()
        .with_config()
        .limit(if provider == FeedId::OpenRouter {
            4 * 1024 * 1024
        } else {
            1024 * 1024
        })
        .read_to_vec()
        .map_err(|_| "invalid-body")?;
    Ok(Fetched::Body { data, etag })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Quote {
    pub rates: Rates,
    pub long_context: Option<LongContext>,
    pub web_search_per_1k: Option<f64>,
    pub last_seen: DateTime<Utc>,
}

impl Quote {
    /// Check normalized rates both on download and on cache load.
    pub(super) fn valid(&self) -> bool {
        valid_rates(&self.rates)
            && self.long_context.as_ref().is_none_or(|tier| {
                (1..=1_000_000_000).contains(&tier.above_prompt_tokens) && valid_rates(&tier.rates)
            })
            && self
                .web_search_per_1k
                .is_none_or(|price| (0.0..=1_000_000.0).contains(&price))
    }
}

#[derive(Deserialize)]
struct Shard {
    id: String,
    models: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct Cost {
    text: Text,
    web_search: Option<Search>,
}

#[derive(Deserialize)]
struct Search {
    price: f64,
}

#[derive(Deserialize)]
struct Text {
    input: Side,
    output: Side,
}

#[derive(Deserialize)]
struct Side {
    unit: Option<String>,
    price: f64,
    #[serde(default)]
    cache: Cache,
    #[serde(default)]
    overrides: Vec<Rule>,
}

#[derive(Deserialize, Default, Clone)]
struct Cache {
    read: Option<f64>,
    write: Option<Write>,
}

#[derive(Deserialize, Clone)]
#[serde(untagged)]
enum Write {
    Flat(f64),
    Timed(BTreeMap<String, f64>),
}

#[derive(Deserialize)]
struct Rule {
    when: Value,
    price: f64,
    cache: Option<Cache>,
}

// Return the standard rate for `day` and, if present, the single prompt-size
// breakpoint that Tracti supports. Reject unfamiliar conditions rather than
// turning a conditional price into a base rate.
impl Side {
    fn resolve(mut self, day: NaiveDate) -> Option<(Self, Option<(u64, Rule)>)> {
        if self.unit.as_deref().is_some_and(|unit| unit != "token") {
            return None;
        }
        let mut tier = None;
        let mut effective: Option<(NaiveDate, Rule)> = None;
        for rule in std::mem::take(&mut self.overrides) {
            let when = rule.when.as_object()?;
            if let Some(context) = when.get("context") {
                let size = context.get("gt")?.as_u64()?;
                if tier.is_some() || when.len() != 1 || context.as_object()?.len() != 1 {
                    return None;
                }
                tier = Some((size, rule));
            } else {
                // Google sometimes announces a future non-batch rate.
                let date = when
                    .get("date")?
                    .get("gte")?
                    .as_str()?
                    .parse::<NaiveDate>()
                    .ok()?;
                if day < date {
                    continue;
                }
                if when["date"].as_object()?.len() != 1
                    || !(when.len() == 1
                        || (when.len() == 2
                            && when.get("not")
                                == Some(&serde_json::json!({"batch":{"equals":true}}))))
                {
                    return None;
                }
                if effective.as_ref().is_none_or(|(start, _)| date > *start) {
                    effective = Some((date, rule));
                }
            }
        }
        if let Some((_, rule)) = effective {
            self.apply(rule);
        }
        Some((self, tier))
    }

    fn apply(&mut self, rule: Rule) {
        // An absent hit price in a changed tier is unknown. Carrying the
        // base price forward could silently replace a published tier rate.
        self.price = rule.price;
        self.cache = rule.cache.unwrap_or_default();
    }
}

fn rates(provider: FeedId, input: &Side, output: &Side) -> Rates {
    let (short, long) = match (&input.cache.write, provider) {
        (None, _) => (None, None),
        // A single write price gives no separate long-retention quote.
        (Some(Write::Flat(price)), _) => (Some(*price), None),
        (Some(Write::Timed(map)), FeedId::Anthropic) => {
            (map.get("5m").copied(), map.get("1h").copied())
        }
        (Some(Write::Timed(map)), FeedId::OpenAi) => {
            (map.get("30m").copied(), map.get("12h").copied())
        }
        (Some(Write::Timed(_)), FeedId::Google | FeedId::OpenRouter) => (None, None),
    };
    Rates {
        input: input.price,
        output: output.price,
        cache_read: input.cache.read,
        cache_write_short: short,
        cache_write_long: long,
    }
}

fn valid_rates(rates: &Rates) -> bool {
    // Reject implausible values as well as ones that could overflow a cost.
    let valid = |v: f64| v > 0.0 && v <= 1_000_000.0;
    valid(rates.input)
        && valid(rates.output)
        && [
            rates.cache_read,
            rates.cache_write_short,
            rates.cache_write_long,
        ]
        .into_iter()
        .flatten()
        .all(valid)
}

fn quote(provider: FeedId, cost: Cost, now: DateTime<Utc>) -> Option<Quote> {
    let (mut input, i) = cost.text.input.resolve(now.date_naive())?;
    let (mut output, o) = cost.text.output.resolve(now.date_naive())?;
    let standard = rates(provider, &input, &output);
    let long_context = match (i, o) {
        (None, None) => None,
        (Some((a, input_rule)), Some((b, output_rule))) if a == b => {
            input.apply(input_rule);
            output.apply(output_rule);
            Some(LongContext {
                above_prompt_tokens: a,
                rates: rates(provider, &input, &output),
            })
        }
        // A partial or mismatched tier cannot describe the entire request.
        _ => return None,
    };
    let quote = Quote {
        rates: standard,
        long_context,
        web_search_per_1k: cost.web_search.map(|s| s.price),
        last_seen: now,
    };
    quote.valid().then_some(quote)
}

pub(super) fn valid_id(feed: FeedId, id: &str) -> bool {
    let component = |s: &str| {
        !s.is_empty()
            && !matches!(s, "." | "..")
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    if id.len() > 128 {
        return false;
    }
    if feed == FeedId::OpenRouter {
        // Only exact, namespaced IDs. Never let a router replace a native
        // model or provide wildcard matching rules.
        id.split_once('/')
            .is_some_and(|(vendor, model)| component(vendor) && component(model))
    } else {
        component(id) && super::strip_date_suffix(id) == id
    }
}

pub(super) fn parse(
    provider: FeedId,
    data: &[u8],
    now: DateTime<Utc>,
) -> Result<BTreeMap<String, Quote>, &'static str> {
    let shard: Shard = serde_json::from_slice(data).map_err(|_| "invalid-catalog")?;
    if shard.id != name(provider) {
        return Err("wrong-provider");
    }
    let mut models = BTreeMap::new();
    for (id, mut model) in shard.models {
        if model["type"] != "chat" || model["id"] != id || !valid_id(provider, &id) {
            continue;
        }
        if let Ok(cost) = serde_json::from_value(model["cost"].take())
            && let Some(price) = quote(provider, cost, now)
        {
            models.insert(id, price);
        }
    }
    if models.is_empty() {
        Err("no-valid-prices")
    } else {
        Ok(models)
    }
}
