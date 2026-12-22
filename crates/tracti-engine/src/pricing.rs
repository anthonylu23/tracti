//! API list prices and per-request cost.
//!
//! Price tables live in `pricing/*.toml` at the repository root and are
//! compiled in. Verified models.dev entries overlay that snapshot. A user
//! file (`[pricing] file = …` in the config) takes precedence over both.
//! Cost is computed per request because long-context tiers depend on each
//! request's prompt size.
//!
//! A model id may carry a reasoning-effort suffix (Antigravity's
//! `claude-opus-5-5-high`); it is ignored when the id itself has no price.
//! A provider that serves other makers' models names their tables in
//! `priced_from`, and those models are priced at their makers' list prices.
//!
//! A cache rate may be omitted when the provider does not publish one. Those
//! tokens are then charged at the standard input rate and the cost is marked
//! `estimated`, so interfaces can flag it.

mod catalog;
mod models_dev;

pub use catalog::PricePollReport;
pub(crate) use models_dev::FeedId;
#[cfg(test)]
pub(crate) use models_dev::Fetched;
pub use tracti_model::{LongContext, PriceRates as Rates};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracti_model::{Cost, Provider, TokenCounts};

const BUILTIN: &[(FeedId, &str, &str)] = &[
    (
        FeedId::Anthropic,
        "anthropic.toml",
        include_str!("../../../pricing/anthropic.toml"),
    ),
    (
        FeedId::OpenAi,
        "openai.toml",
        include_str!("../../../pricing/openai.toml"),
    ),
    (
        FeedId::Google,
        "google.toml",
        include_str!("../../../pricing/google.toml"),
    ),
    (
        FeedId::OpenRouter,
        "openrouter.toml",
        include_str!("../../../pricing/openrouter.toml"),
    ),
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelPrice {
    #[serde(rename = "match")]
    pub patterns: Vec<String>,
    #[serde(flatten)]
    pub rates: Rates,
    pub long_context: Option<LongContext>,
    pub web_search_per_1k: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Meta {
    pub provider: Provider,
    pub as_of: Option<String>,
    pub source: Option<String>,
    #[serde(default)]
    pub web_search_per_1k: f64,
    /// Providers whose tables price the models this file does not list
    /// (e.g. Antigravity serving Claude and GPT models).
    #[serde(default)]
    pub priced_from: Vec<Provider>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PriceFile {
    pub meta: Meta,
    #[serde(default, rename = "model")]
    pub models: Vec<ModelPrice>,
}

#[derive(Debug, Clone, Default)]
pub struct PriceBook {
    /// Later files win (user overrides are appended last and searched first).
    files: Vec<PriceFile>,
}

impl PriceBook {
    pub fn builtin() -> PriceBook {
        Self::snapshot().clone()
    }

    fn snapshot() -> &'static PriceBook {
        static SNAPSHOT: std::sync::OnceLock<PriceBook> = std::sync::OnceLock::new();
        SNAPSHOT.get_or_init(|| {
            let mut book = PriceBook::default();
            for (_, name, text) in BUILTIN {
                book.add_toml(text)
                    .unwrap_or_else(|e| panic!("built-in pricing/{name} is invalid: {e:#}"));
            }
            book
        })
    }

    pub fn add_toml(&mut self, text: &str) -> Result<()> {
        let file: PriceFile = toml::from_str(text).context("parsing pricing table")?;
        self.files.push(file);
        Ok(())
    }

    /// Hash the rates and matching rules, never poll times, errors or comments.
    /// Splitting a row of identical aliases into individual prices is a no-op.
    pub fn fingerprint(&self) -> String {
        let mut hash = 0;
        for file in &self.files {
            let mut entries = Vec::new();
            for model in &file.models {
                for pattern in self.active_patterns(file.meta.provider, model) {
                    entries.push((
                        pattern,
                        &model.rates,
                        &model.long_context,
                        model
                            .web_search_per_1k
                            .unwrap_or(file.meta.web_search_per_1k),
                    ));
                }
            }
            entries.sort_by_key(|e| e.0);
            let bytes = serde_json::to_vec(&(file.meta.provider, &file.meta.priced_from, entries))
                .expect("price tables serialize");
            hash = fnv1a(hash, &bytes);
        }
        format!("{hash:016x}")
    }

    pub fn files(&self) -> &[PriceFile] {
        &self.files
    }

    /// Hide overridden patterns from both the public view and the fingerprint.
    fn active_patterns<'a>(
        &'a self,
        provider: Provider,
        model: &'a ModelPrice,
    ) -> impl Iterator<Item = &'a String> {
        model.patterns.iter().filter(move |id| {
            self.lookup_in(provider, id)
                .is_some_and(|(_, active)| std::ptr::eq(model, active))
        })
    }

    /// The price entry and provider metadata for a model: from the
    /// provider's own tables, else from those its tables name in
    /// `priced_from`. An id with no price of its own is tried again without
    /// a reasoning-effort suffix.
    pub fn lookup(&self, provider: Provider, model: &str) -> Option<(&Meta, &ModelPrice)> {
        let model = if model.contains('/') {
            model
        } else {
            strip_date_suffix(model)
        };
        let mut providers = vec![provider];
        for f in self
            .files
            .iter()
            .rev()
            .filter(|f| f.meta.provider == provider)
        {
            for p in &f.meta.priced_from {
                if !providers.contains(p) {
                    providers.push(*p);
                }
            }
        }
        providers.iter().find_map(|&p| self.lookup_in(p, model))
    }

    /// Search each file in priority order. A precise price for a base
    /// model wins over a legacy prefix matching its effort suffix.
    fn lookup_in(&self, provider: Provider, model: &str) -> Option<(&Meta, &ModelPrice)> {
        let namespaced = model.contains('/');
        let effort_base = if namespaced {
            None
        } else {
            strip_effort_suffix(model)
        };
        for (index, file) in self.files.iter().enumerate().rev() {
            if file.meta.provider != provider {
                continue;
            }
            // Avoid scanning the entire router catalog for every native request.
            if !namespaced && self.feed_id(index) == Some(FeedId::OpenRouter) {
                continue;
            }
            for id in std::iter::once(model).chain(effort_base) {
                if let Some(m) = file
                    .models
                    .iter()
                    .find(|m| m.patterns.iter().any(|p| p == id))
                {
                    return Some((&file.meta, m));
                }
            }
            let best = file
                .models
                .iter()
                .flat_map(|m| m.patterns.iter().map(move |p| (m, p)))
                .filter_map(|(m, p)| {
                    p.strip_suffix('*')
                        .filter(|pre| model.starts_with(pre))
                        .map(|pre| (m, pre.len()))
                })
                .max_by_key(|(_, len)| *len);
            if let Some((m, _)) = best {
                return Some((&file.meta, m));
            }
        }
        None
    }

    /// API-equivalent cost of one request, or `None` if the model is unknown.
    pub fn cost(&self, provider: Provider, model: &str, t: &TokenCounts) -> Option<Cost> {
        let (meta, price) = self.lookup(provider, model)?;
        let rates = match &price.long_context {
            Some(lc) if t.prompt() > lc.above_prompt_tokens => &lc.rates,
            _ => &price.rates,
        };
        let per = |n: u64, rate: f64| n as f64 * rate / 1_000_000.0;
        let mut estimated = false;
        // A missing cache rate falls back to the standard input rate.
        let mut cache_rate = |n: u64, rate: Option<f64>| match rate {
            Some(r) => per(n, r),
            None => {
                estimated |= n > 0;
                per(n, rates.input)
            }
        };
        let cache_read = cache_rate(t.cache_read, rates.cache_read);
        let cache_write = cache_rate(t.cache_write_short, rates.cache_write_short)
            + cache_rate(t.cache_write_long, rates.cache_write_long);
        Some(Cost {
            input: per(t.input, rates.input),
            cache_read,
            cache_write,
            output: per(t.output, rates.output),
            other: t.web_search_requests as f64
                * price.web_search_per_1k.unwrap_or(meta.web_search_per_1k)
                / 1000.0,
            estimated,
        })
    }
}

/// `claude-opus-5-5-high` → `claude-opus-5-5`. The suffixes are agy's
/// `--effort` levels.
fn strip_effort_suffix(model: &str) -> Option<&str> {
    const EFFORTS: [&str; 6] = ["none", "low", "medium", "high", "xhigh", "max"];
    model
        .rsplit_once('-')
        .filter(|(_, tail)| EFFORTS.contains(tail))
        .map(|(head, _)| head)
}

/// `claude-3-5-sonnet-20241022` → `claude-3-5-sonnet`.
fn strip_date_suffix(model: &str) -> &str {
    match model.rsplit_once('-') {
        Some((head, tail)) if tail.len() == 8 && tail.chars().all(|c| c.is_ascii_digit()) => head,
        _ => model,
    }
}

fn fnv1a(seed: u64, bytes: &[u8]) -> u64 {
    let mut h = if seed == 0 {
        0xcbf2_9ce4_8422_2325
    } else {
        seed
    };
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn builtin_input_cache_hit_and_output_rates_cover_every_tier() {
        for file in PriceBook::builtin().files() {
            for model in &file.models {
                let long = model.long_context.as_ref().map(|tier| &tier.rates);
                for rates in std::iter::once(&model.rates).chain(long) {
                    assert!(
                        [Some(rates.input), rates.cache_read, Some(rates.output)]
                            .into_iter()
                            .all(|rate| rate.is_some_and(|r| r.is_finite() && r > 0.0)),
                        "missing or invalid rate for {:?}: {rates:?}",
                        model.patterns
                    );
                }
            }
        }
    }

    #[test]
    fn astra_cache_hits_count_towards_the_long_context_threshold() {
        let book = PriceBook::builtin();
        for (input, hit_rate) in [(1_000, 0.40), (1_001, 0.80)] {
            let tokens = TokenCounts {
                input,
                cache_read: 271_000,
                ..Default::default()
            };
            let cost = book
                .cost(Provider::Codex, "gpt-6.3-astra", &tokens)
                .unwrap();
            assert!(close(cost.cache_read, 0.271 * hit_rate));
            assert!(!cost.estimated);
        }
    }

    #[test]
    fn builtin_tables_parse_and_price_every_bucket() {
        let book = PriceBook::builtin();
        let t = TokenCounts {
            input: 1_000_000,
            cache_read: 1_000_000,
            cache_write_short: 1_000_000,
            cache_write_long: 1_000_000,
            output: 1_000_000,
            reasoning: 0,
            web_search_requests: 1000,
        };
        // Long-context rates apply: prompt is 4M tokens. Opus 5.5 has no long-context tier.
        let c = book.cost(Provider::Claude, "claude-opus-5-5", &t).unwrap();
        assert!(
            close(c.input, 4.0)
                && close(c.cache_read, 0.2)
                && close(c.cache_write, 13.0)
                && close(c.output, 20.0)
        );
        assert!(close(c.other, 10.0));
    }

    #[test]
    fn long_context_tier_switches_on_prompt_size() {
        let book = PriceBook::builtin();
        let small = TokenCounts {
            input: 100_000,
            output: 1_000_000,
            ..Default::default()
        };
        let big = TokenCounts {
            input: 300_000,
            output: 1_000_000,
            ..Default::default()
        };
        let s = book.cost(Provider::Codex, "gpt-6.2-sol", &small).unwrap();
        let b = book.cost(Provider::Codex, "gpt-6.2-sol", &big).unwrap();
        assert!(close(s.output, 10.0) && close(b.output, 15.0));
        assert!(close(b.input, 300_000.0 * 4.0 / 1e6));
    }

    #[test]
    fn matching_rules() {
        let book = PriceBook::builtin();
        assert!(
            book.lookup(Provider::Claude, "claude-haiku-4-5-20251001")
                .is_some()
        );
        assert!(book.lookup(Provider::Claude, "claude-sonnet-4-5").is_some());
        let (_, sonnet) = book
            .lookup(Provider::Claude, "claude-sonnet-4-20250514")
            .unwrap();
        assert_eq!(sonnet.rates.cache_read, Some(0.30));
        let (_, hydrogen) = book
            .lookup(Provider::Antigravity, "gemini-4-hydrogen-xhigh")
            .unwrap();
        assert_eq!(hydrogen.rates.cache_read, Some(0.075));
        assert!(
            book.lookup(Provider::Claude, "gpt-6.2-sol").is_none(),
            "provider-scoped"
        );
        assert!(book.lookup(Provider::Codex, "gpt-7-unknown").is_none());
        // `claude-opus-5` must not swallow `claude-opus-5-5`.
        let (_, p) = book.lookup(Provider::Claude, "claude-opus-5-5").unwrap();
        assert!(close(p.rates.input, 4.0));
    }

    #[test]
    fn antigravity_prices_third_party_models_at_their_makers_rates() {
        let book = PriceBook::builtin();
        // As agy names it: the effort level is part of the id.
        let (meta, p) = book
            .lookup(Provider::Antigravity, "claude-opus-5-5-high")
            .unwrap();
        assert_eq!(meta.provider, Provider::Claude);
        assert!(close(p.rates.input, 4.0));
        let (meta, _) = book.lookup(Provider::Antigravity, "gpt-6.2-sol").unwrap();
        assert_eq!(meta.provider, Provider::Codex);
        // Its own models still come from its own table.
        let (meta, _) = book.lookup(Provider::Antigravity, "gemini-4-neon").unwrap();
        assert_eq!(meta.provider, Provider::Antigravity);
        // Fallbacks are one-way, and an unknown id stays unpriced.
        assert!(book.lookup(Provider::Claude, "gemini-4-neon").is_none());
        assert!(
            book.lookup(Provider::Antigravity, "claude-unknown-high")
                .is_none()
        );
        // Only effort words are stripped.
        assert_eq!(
            strip_effort_suffix("claude-opus-5-5-xhigh"),
            Some("claude-opus-5-5")
        );
        assert_eq!(strip_effort_suffix("gpt-6-luna"), None);
    }

    #[test]
    fn exact_override_beats_a_bundled_prefix_for_effort_suffixed_ids() {
        let mut book = PriceBook::builtin();
        book.add_toml(
            r#"[meta]
provider = "claude"
[[model]]
match = ["claude-haiku-4-5"]
input = 1.234
output = 5.678
"#,
        )
        .unwrap();
        let (_, price) = book
            .lookup(Provider::Antigravity, "claude-haiku-4-5-high")
            .unwrap();
        assert_eq!(price.rates.input, 1.234);
    }

    #[test]
    fn user_overrides_win_and_change_fingerprint() {
        let mut book = PriceBook::builtin();
        let before = book.fingerprint();
        book.add_toml(
            "[meta]\nprovider = \"codex\"\n[[model]]\nmatch = [\"gpt-6.2-sol\"]\ninput = 1.0\ncache_write_short = 1.0\ncache_write_long = 1.0\ncache_read = 1.0\noutput = 1.0\n",
        )
        .unwrap();
        assert_ne!(before, book.fingerprint());
        let (_, p) = book.lookup(Provider::Codex, "gpt-6.2-sol").unwrap();
        assert!(close(p.rates.output, 1.0));
    }

    #[test]
    fn missing_cache_rate_uses_input_rate_and_flags_estimate() {
        let mut book = PriceBook::builtin();
        // A model whose cache-read rate is not published.
        book.add_toml(
            "[meta]\nprovider = \"claude\"\n[[model]]\nmatch = [\"claude-test-1\"]\ninput = 0.10\ncache_write_short = 0.125\ncache_write_long = 0.20\noutput = 0.50\n",
        )
        .unwrap();
        let reads = TokenCounts {
            input: 10_000,
            cache_read: 50_000,
            output: 0,
            ..Default::default()
        };
        let c = book
            .cost(Provider::Claude, "claude-test-1", &reads)
            .unwrap();
        assert!(
            close(c.cache_read, 50_000.0 * 0.10 / 1e6),
            "charged at the $0.10 input rate"
        );
        assert!(c.estimated);
        // No cache reads: nothing was assumed.
        let plain = TokenCounts {
            input: 1_000,
            output: 1_000,
            ..Default::default()
        };
        assert!(
            !book
                .cost(Provider::Claude, "claude-test-1", &plain)
                .unwrap()
                .estimated
        );
        // Fully published models are never estimated.
        assert!(
            !book
                .cost(Provider::Claude, "claude-opus-5-5", &reads)
                .unwrap()
                .estimated
        );
    }
}
