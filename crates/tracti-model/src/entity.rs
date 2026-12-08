//! Entities the API returns: accounts, machines, projects, sessions, plan meters.

use crate::ids::Provider;
use crate::tokens::{Cost, TokenCounts};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// One login on one provider. Several accounts per provider are supported.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Account {
    pub provider: Provider,
    /// Provider-stable account id (Claude `accountUuid`, Codex `chatgpt_account_id`).
    pub account_id: String,
    /// Human plan name as detected, e.g. "Max 5x", "Ultra", "Plus".
    pub plan: Option<String>,
    /// Raw tier string from the provider, e.g. `default_claude_max_5x`.
    pub tier: Option<String>,
    /// User-chosen label from config.
    pub label: Option<String>,
    /// Machines this account was seen on.
    pub machines: Vec<String>,
    /// Where the plan came from (e.g. `~/.claude.json`, `id_token`, `session log`).
    pub source: Option<String>,
    pub detected_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Machine {
    pub name: String,
    pub hostname: String,
    pub first_seen: DateTime<Utc>,
    /// Last time this machine's data was scanned or pulled.
    pub last_seen: DateTime<Utc>,
    /// Operating system, e.g. `linux`, `macos` (as the machine reported it).
    #[serde(default)]
    pub os: Option<String>,
    /// `tracti` version on the machine.
    #[serde(default)]
    pub version: Option<String>,
    /// Last time data was pulled from this machine (absent for the
    /// answering machine itself).
    #[serde(default)]
    pub last_sync: Option<DateTime<Utc>>,
}

/// A peer this machine pulls from (`[[peers]]` in the config).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PeerStatus {
    /// The SSH destination, as configured.
    pub peer: String,
    /// The machine name the peer reported.
    pub machine: Option<String>,
    /// Last successful pull.
    pub last_pull: Option<DateTime<Utc>>,
    /// Last attempt (successful or not).
    pub last_attempt: Option<DateTime<Utc>>,
    /// Why the last attempt failed, if it did.
    pub last_error: Option<String>,
}

/// Where API answers come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DataSource {
    /// This machine's store: its own usage plus what it pulled from peers.
    Local,
    /// Another machine's `tracti serve`, over HTTP.
    Server,
}

/// `GET /v1/status`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Status {
    pub source: DataSource,
    /// The machine answering.
    pub machine: String,
    /// `tracti` version answering.
    pub version: String,
    pub now: DateTime<Utc>,
    /// Random id of the answering database (see [`crate::SyncBatch::db_id`]).
    pub db_id: String,
    /// Every machine with data, with freshness.
    pub machines: Vec<Machine>,
    /// The peers the answering machine pulls from.
    #[serde(default)]
    pub peers: Vec<PeerStatus>,
    /// The answering machine's polling of the providers' plan-usage
    /// endpoints, one entry per account it has polled (polling state is
    /// local to each machine).
    #[serde(default)]
    pub meter_polls: Vec<MeterPollStatus>,
}

/// One account's plan-meter polling state on the answering machine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MeterPollStatus {
    pub provider: Provider,
    pub account_id: String,
    pub last_attempt: Option<DateTime<Utc>>,
    /// Last successful poll.
    pub last_ok: Option<DateTime<Utc>>,
    /// Backing off: no poll before this time.
    pub next_at: Option<DateTime<Utc>>,
    /// Current backoff in seconds (0 after a success).
    pub backoff_secs: u64,
    /// Fixed code of the last failure (e.g. `http-429`, `token-expired`),
    /// cleared on success.
    pub last_error: Option<String>,
    /// Newest reading of this account from any machine and source.
    pub newest_reading: Option<DateTime<Utc>>,
}

/// How a working directory was mapped to a project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResolveMethod {
    /// A `[[rules]]` entry in the config matched.
    Rule,
    /// Live git inspection of the directory (worktrees folded into their repo).
    Git,
    /// Git metadata recorded by the agent tool itself (e.g. Codex `session_meta.git`).
    ToolMetadata,
    /// Heuristic, e.g. stripping `.claude/worktrees/<name>`.
    Heuristic,
    /// Not resolved; usage counts as unassigned on its machine.
    Unresolved,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Project {
    /// Canonical id: normalized remote (`github.com/owner/repo`) or `local:<root>`.
    pub id: String,
    pub name: String,
    pub root: Option<String>,
    pub remote: Option<String>,
}

/// A project with usage totals for a time range.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectSummary {
    pub project: Project,
    /// Sessions with usage in range, excluding subagents.
    pub sessions: u64,
    pub machines: Vec<String>,
    pub tokens: TokenCounts,
    pub cost: Cost,
    pub last_active: Option<DateTime<Utc>>,
}

/// A working directory that did not resolve to a project, with its usage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UnresolvedDir {
    pub cwd: String,
    pub machine: String,
    /// Sessions with usage in range, excluding subagents.
    pub sessions: u64,
    pub cost: Cost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    /// A top-level session the user (or a launcher) started.
    Main,
    /// Spawned by another session (Claude subagent, Codex `spawn_agent` thread).
    Subagent,
    /// Continues another session (compaction, resume, fork).
    Continuation,
}

/// One agent session (Claude session, Codex thread) with usage totals.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Session {
    pub provider: Provider,
    pub session_id: String,
    pub kind: SessionKind,
    pub parent_session_id: Option<String>,
    /// Subagent name or path where the tool records one (e.g. `/root/lit_search`).
    pub agent_name: Option<String>,
    pub account_id: Option<String>,
    pub machine: String,
    pub cwd: Option<String>,
    pub project_id: Option<String>,
    pub git_branch: Option<String>,
    pub title: Option<String>,
    pub models: Vec<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub last_at: Option<DateTime<Utc>>,
    pub tokens: TokenCounts,
    pub cost: Cost,
    /// Cost the tool itself reported, where available (Claude `cost-state`), for cross-checks.
    pub reported_cost_usd: Option<f64>,
    /// The session's own launches (`tracti hook session-start`), oldest
    /// first: tags, Rex pane, start source, launching programs. Empty for
    /// sessions that inherit their root's (subagents) or predate the hook.
    #[serde(default)]
    pub launches: Vec<crate::ingest::SessionLaunch>,
}

/// Rate-limit window kinds providers report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WindowKind {
    FiveHour,
    Weekly,
    Other,
}

impl WindowKind {
    pub fn from_minutes(m: u64) -> WindowKind {
        match m {
            300 => WindowKind::FiveHour,
            10080 => WindowKind::Weekly,
            _ => WindowKind::Other,
        }
    }
}

/// The latest reading of one plan window for one account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MeterWindow {
    pub provider: Provider,
    pub account_id: Option<String>,
    pub window: WindowKind,
    pub window_minutes: u64,
    /// `""` for the plan-wide window; see [`crate::meter`].
    #[serde(default)]
    pub scope: String,
    /// 0–100.
    pub used_percent: f64,
    pub resets_at: Option<DateTime<Utc>>,
    pub observed_at: DateTime<Utc>,
    pub plan: Option<String>,
    /// Where the reading came from (`codex_log`, `claude_oauth_usage`, …).
    pub source: String,
    pub machine: String,
}
