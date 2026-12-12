//! Records collectors produce and the store ingests.
//!
//! The same types travel between machines (`tracti pull`), so every record
//! carries a stable key: receiving a batch twice is harmless.

use crate::ids::Provider;
use crate::tokens::TokenCounts;
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// One model request's usage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UsageEvent {
    /// Globally unique, stable key, e.g. `claude:<message id>:<request id>` or
    /// `codex:<response id>`. Duplicate token buckets merge by maximum.
    pub key: String,
    pub provider: Provider,
    pub session_id: String,
    pub account_id: Option<String>,
    pub ts: DateTime<Utc>,
    pub model: String,
    pub tokens: TokenCounts,
}

/// Keep the first identified model for a request. A numeric Antigravity
/// enum is more informative than "unknown", but a name supersedes both.
pub fn preferred_model<'a>(current: &'a str, incoming: &'a str) -> &'a str {
    fn quality(model: &str) -> u8 {
        match model {
            "" | "unknown" => 0,
            m if m.starts_with("antigravity-model-") => 1,
            _ => 2,
        }
    }
    if quality(incoming) > quality(current) {
        incoming
    } else {
        current
    }
}

/// What a log revealed about a session. Observations merge: earliest start,
/// latest activity, first non-empty value for everything else.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SessionObservation {
    pub provider: Option<Provider>,
    pub session_id: String,
    pub kind: Option<crate::entity::SessionKind>,
    pub parent_session_id: Option<String>,
    pub agent_name: Option<String>,
    pub account_id: Option<String>,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    /// Repository URL recorded by the tool, used as a project-resolution hint.
    pub git_remote: Option<String>,
    pub title: Option<String>,
    pub first_ts: Option<DateTime<Utc>>,
    pub last_ts: Option<DateTime<Utc>>,
    pub reported_cost_usd: Option<f64>,
    pub tool_version: Option<String>,
}

/// One rate-limit window reading.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MeterReading {
    pub provider: Provider,
    pub account_id: Option<String>,
    pub window_minutes: u64,
    /// `""` for the plan-wide window, `model:<name>` for a model-scoped
    /// limit, `surface:<key>` for a surface's share (see [`crate::meter`]).
    #[serde(default)]
    pub scope: String,
    pub used_percent: f64,
    pub resets_at: Option<DateTime<Utc>>,
    pub observed_at: DateTime<Utc>,
    pub plan: Option<String>,
    pub source: String,
}

/// Account/plan detected from a tool's local login state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DetectedAccount {
    pub provider: Provider,
    pub account_id: String,
    pub plan: Option<String>,
    pub tier: Option<String>,
    pub source: String,
}

/// Everything one collector pass over one file produced.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct IngestBatch {
    pub events: Vec<UsageEvent>,
    pub sessions: Vec<SessionObservation>,
    pub meters: Vec<MeterReading>,
}

impl IngestBatch {
    pub fn is_empty(&self) -> bool {
        self.events.is_empty() && self.sessions.is_empty() && self.meters.is_empty()
    }

    pub fn extend(&mut self, o: IngestBatch) {
        self.events.extend(o.events);
        self.sessions.extend(o.sessions);
        self.meters.extend(o.meters);
    }
}

/// One start of an agent session, captured by `tracti hook session-start` (a
/// Claude Code / Codex `SessionStart` hook): who launched it and where.
/// A session has one launch per start (startup, resume, clear, compact,
/// fork); usage at a time belongs to the session's latest launch at or
/// before it. Key: `(provider, session_id, started_at)`.
///
/// Never carries command lines, prompts or environment values other than
/// the `TRACTI_TAG` tags and the Rex pane: only program names.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SessionLaunch {
    pub provider: Provider,
    pub session_id: String,
    /// When the hook ran (stored in ms).
    pub started_at: DateTime<Utc>,
    /// The tool's start reason: `startup`, `resume`, `clear`, `compact`,
    /// `fork` (as reported).
    #[serde(default)]
    pub source: Option<String>,
    /// Tags from `TRACTI_TAG` (comma- or space-separated), normalized with
    /// [`normalize_tags`].
    #[serde(default)]
    pub tags: Vec<String>,
    /// The Rex pane (`REX_BLOCK`, e.g. `block:01a2…`) the session ran in.
    #[serde(default)]
    pub rex_block: Option<String>,
    /// The pane's label when the session started (e.g. `cc:refactor-api`).
    #[serde(default)]
    pub rex_label: Option<String>,
    /// The Rex session containing the pane.
    #[serde(default)]
    pub rex_session: Option<String>,
    /// Program names of the launching processes, nearest parent first
    /// (e.g. `["bash", "rex", "systemd"]`); never arguments.
    #[serde(default)]
    pub ancestry: Vec<String>,
}

/// Most tags kept per launch.
pub const MAX_TAGS: usize = 8;
/// Longest tag kept.
pub const MAX_TAG_LEN: usize = 64;

/// Parse a `TRACTI_TAG` value: tags separated by commas or whitespace; each is
/// trimmed of `/` at the ends, must be 1–[`MAX_TAG_LEN`] characters of
/// `[A-Za-z0-9._/-]` (others are dropped, not repaired), and is
/// hierarchical by `/` (`team/lane-3` is under `team`). Duplicates are
/// removed, order kept, at most [`MAX_TAGS`].
pub fn normalize_tags(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in raw.split(|c: char| c == ',' || c.is_whitespace()) {
        let t = t.trim_matches('/');
        if t.is_empty()
            || t.len() > MAX_TAG_LEN
            || t.contains("//")
            || !t
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-'))
        {
            continue;
        }
        if !out.iter().any(|o| o == t) {
            out.push(t.to_string());
        }
        if out.len() == MAX_TAGS {
            break;
        }
    }
    out
}

/// Whether `tag` is `filter` or below it (`team/lane-3` matches `team`).
pub fn tag_matches(tag: &str, filter: &str) -> bool {
    tag == filter
        || (tag.len() > filter.len()
            && tag.starts_with(filter)
            && tag.as_bytes()[filter.len()] == b'/')
}

#[cfg(test)]
mod launch_tests {
    use super::*;

    #[test]
    fn tags_are_normalized() {
        assert_eq!(
            normalize_tags(" team/lane-3, exp1  team/lane-3 /a/ bad$tag ,,"),
            vec!["team/lane-3", "exp1", "a"]
        );
        assert_eq!(normalize_tags("a//b x"), vec!["x"]);
        assert!(normalize_tags(&"x".repeat(65)).is_empty());
        let many = (0..20)
            .map(|i| format!("t{i}"))
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(normalize_tags(&many).len(), MAX_TAGS);
    }

    #[test]
    fn tags_match_by_prefix() {
        assert!(tag_matches("team", "team"));
        assert!(tag_matches("team/lane-3", "team"));
        assert!(!tag_matches("teamx", "team"));
        assert!(!tag_matches("team", "team/lane-3"));
    }
}
