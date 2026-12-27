//! Token counts normalized across providers, and their API-equivalent cost.
//!
//! Providers disagree on what "input tokens" means: Anthropic reports
//! uncached input separately from cache reads and writes, while OpenAI's
//! `input_tokens` *includes* cached tokens. Collectors normalize into
//! [`TokenCounts`], where the input buckets are disjoint and sum to the
//! prompt size.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::ops::{Add, AddAssign};

/// Disjoint token buckets for one or more model requests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TokenCounts {
    /// Uncached prompt tokens.
    pub input: u64,
    /// Prompt tokens served from the prompt cache.
    pub cache_read: u64,
    /// Prompt tokens written to the cache with the short retention
    /// (Anthropic: 5 minutes; OpenAI: 30 minutes).
    pub cache_write_short: u64,
    /// Prompt tokens written to the cache with the long retention
    /// (Anthropic: 1 hour; OpenAI: 12 hours).
    pub cache_write_long: u64,
    /// Generated tokens, including reasoning/thinking tokens.
    pub output: u64,
    /// The reasoning/thinking part of `output` (informational, already in `output`).
    pub reasoning: u64,
    /// Server-side web search requests (billed per request by some providers).
    #[serde(default)]
    pub web_search_requests: u64,
}

impl TokenCounts {
    /// Total prompt size: every input bucket.
    pub fn prompt(&self) -> u64 {
        self.input + self.cache_read + self.cache_write_short + self.cache_write_long
    }

    /// Prompt plus output.
    pub fn total(&self) -> u64 {
        self.prompt() + self.output
    }

    /// Share of the prompt served from cache, if there was a prompt.
    pub fn cache_hit_ratio(&self) -> Option<f64> {
        let p = self.prompt();
        (p > 0).then_some(self.cache_read as f64 / p as f64)
    }

    pub fn is_zero(&self) -> bool {
        *self == TokenCounts::default()
    }

    /// Field-wise maximum. Used to merge repeated log lines for the same request,
    /// where early copies can carry placeholder zeros.
    pub fn max(self, o: TokenCounts) -> TokenCounts {
        TokenCounts {
            input: self.input.max(o.input),
            cache_read: self.cache_read.max(o.cache_read),
            cache_write_short: self.cache_write_short.max(o.cache_write_short),
            cache_write_long: self.cache_write_long.max(o.cache_write_long),
            output: self.output.max(o.output),
            reasoning: self.reasoning.max(o.reasoning),
            web_search_requests: self.web_search_requests.max(o.web_search_requests),
        }
    }

    /// Field-wise saturating difference (`self - o`).
    pub fn saturating_sub(self, o: TokenCounts) -> TokenCounts {
        TokenCounts {
            input: self.input.saturating_sub(o.input),
            cache_read: self.cache_read.saturating_sub(o.cache_read),
            cache_write_short: self.cache_write_short.saturating_sub(o.cache_write_short),
            cache_write_long: self.cache_write_long.saturating_sub(o.cache_write_long),
            output: self.output.saturating_sub(o.output),
            reasoning: self.reasoning.saturating_sub(o.reasoning),
            web_search_requests: self
                .web_search_requests
                .saturating_sub(o.web_search_requests),
        }
    }
}

impl Add for TokenCounts {
    type Output = TokenCounts;
    fn add(mut self, o: TokenCounts) -> TokenCounts {
        self += o;
        self
    }
}

impl AddAssign for TokenCounts {
    fn add_assign(&mut self, o: TokenCounts) {
        self.input += o.input;
        self.cache_read += o.cache_read;
        self.cache_write_short += o.cache_write_short;
        self.cache_write_long += o.cache_write_long;
        self.output += o.output;
        self.reasoning += o.reasoning;
        self.web_search_requests += o.web_search_requests;
    }
}

/// API-equivalent cost in USD, split by what was billed.
///
/// On subscription plans nothing is billed per token; this is what the same
/// traffic would have cost at list API prices, and is comparable across
/// providers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Cost {
    pub input: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub output: f64,
    /// Web search and other per-request charges.
    pub other: f64,
    /// True when any part was priced with an assumed rate (e.g. a model with
    /// no published cache price, whose cache tokens were charged at the
    /// standard input rate). Sums are estimated if any part is.
    #[serde(default)]
    pub estimated: bool,
}

impl Cost {
    pub fn total(&self) -> f64 {
        self.input + self.cache_read + self.cache_write + self.output + self.other
    }
}

impl Add for Cost {
    type Output = Cost;
    fn add(mut self, o: Cost) -> Cost {
        self += o;
        self
    }
}

impl AddAssign for Cost {
    fn add_assign(&mut self, o: Cost) {
        self.input += o.input;
        self.cache_read += o.cache_read;
        self.cache_write += o.cache_write;
        self.output += o.output;
        self.other += o.other;
        self.estimated |= o.estimated;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_merges_placeholder_zeros() {
        let placeholder = TokenCounts::default();
        let real = TokenCounts {
            input: 4,
            output: 3700,
            cache_read: 319_881,
            ..Default::default()
        };
        assert_eq!(placeholder.max(real), real);
        assert_eq!(real.max(placeholder), real);
    }

    #[test]
    fn prompt_and_ratio() {
        let t = TokenCounts {
            input: 10,
            cache_read: 80,
            cache_write_short: 10,
            output: 5,
            ..Default::default()
        };
        assert_eq!(t.prompt(), 100);
        assert_eq!(t.total(), 105);
        assert_eq!(t.cache_hit_ratio(), Some(0.8));
        assert_eq!(TokenCounts::default().cache_hit_ratio(), None);
    }
}
