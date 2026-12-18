//! Entities the API returns: accounts, machines, projects, sessions, plan meters.

use crate::ids::Provider;
use crate::tokens::{Cost, TokenCounts};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Stable is always the default for existing installations.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum UpdateChannel {
    #[default]
    Stable,
    Development,
}

/// A validated version label. Development builds share a rolling GitHub prerelease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Release {
    pub tag: String,
}

impl Release {
    pub fn github_tag(&self) -> &str {
        if self.tag.contains("-dev.") {
            "development"
        } else {
            &self.tag
        }
    }

    pub fn url(&self) -> String {
        format!(
            "{}/releases/tag/{}",
            env!("CARGO_PKG_REPOSITORY"),
            self.github_tag()
        )
    }
}

/// A continuous subscription period. Times describe observations, not billing dates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PlanPeriod {
    pub plan: String,
    pub tier: Option<String>,
    pub since: DateTime<Utc>,
    pub last_observed: DateTime<Utc>,
    pub source: String,
    pub machine: String,
}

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
    /// Oldest first. The last period is current.
    #[serde(default)]
    pub plan_history: Vec<PlanPeriod>,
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
    /// In no repository: the directory itself is the project
    /// (`dir:<machine>:<path>`). Never exported: each store derives it from
    /// an unresolved mapping.
    Directory,
    /// Not resolved (no directory known); usage counts as unassigned.
    Unresolved,
}

/// Prefix of a directory project's id (`dir:<machine>:<path>`).
pub const DIR_PROJECT_PREFIX: &str = "dir:";

/// The id of the project a directory outside any repository is: scoped by
/// machine, since the same path on two machines is not the same work.
pub fn dir_project_id(machine: &str, path: &str) -> String {
    format!("{DIR_PROJECT_PREFIX}{machine}:{path}")
}

/// Whether a project id names a directory outside any repository.
pub fn is_dir_project(id: &str) -> bool {
    id.starts_with(DIR_PROJECT_PREFIX)
}

/// The machine a `dir:` or `local:<machine>:<root>` id is scoped to.
pub fn project_machine(id: &str) -> Option<&str> {
    let rest = id
        .strip_prefix(DIR_PROJECT_PREFIX)
        .or_else(|| id.strip_prefix("local:"))?;
    let (machine, path) = rest.split_once(':')?;
    (!machine.is_empty() && !machine.contains('/') && path.starts_with('/')).then_some(machine)
}

/// Display names that tell projects apart: a name shared by several
/// projects gains its owner (`owner/repo` for a remote) or, for a
/// machine-scoped project, its machine (`~ (laptop)`); a name still shared
/// after that becomes the id. `names` maps id → name and is changed in place.
pub fn disambiguate_names(names: &mut std::collections::BTreeMap<String, String>) {
    use std::collections::BTreeMap;
    let count = |names: &BTreeMap<String, String>| {
        let mut n: BTreeMap<String, usize> = BTreeMap::new();
        for v in names.values() {
            *n.entry(v.clone()).or_default() += 1;
        }
        n
    };
    let shared = count(names);
    for (id, name) in names.iter_mut() {
        if shared[name.as_str()] < 2 {
            continue;
        }
        *name = if let Some(machine) = project_machine(id) {
            format!("{name} ({machine})")
        } else if let Some((_, path)) = id.split_once('/').filter(|_| !id.contains(':')) {
            path.to_string()
        } else {
            id.clone()
        };
    }
    let shared = count(names);
    for (id, name) in names.iter_mut() {
        if shared[name.as_str()] > 1 {
            *name = id.clone();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Project {
    /// Canonical id: normalized remote (`github.com/owner/repo`), a
    /// repository without a remote (`local:<machine>:<root>`), or a
    /// directory outside any repository (`dir:<machine>:<path>`).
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

/// A working directory outside any repository (its own `dir:` project, or
/// none when unknown), with its usage.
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn project_machine_of_scoped_ids() {
        assert_eq!(project_machine("dir:laptop:/home/me/x"), Some("laptop"));
        assert_eq!(project_machine("local:pc:/srv/repo"), Some("pc"));
        // A filesystem remote (`local:<path>`) is not machine-scoped.
        assert_eq!(project_machine("local:/srv/git/repo.git"), None);
        assert_eq!(project_machine("github.com/me/repo"), None);
        assert!(is_dir_project(&dir_project_id("pc", "/tmp/x")));
    }

    #[test]
    fn shared_names_are_told_apart() {
        let mut names: BTreeMap<String, String> = [
            ("github.com/me/app", "app"),
            ("github.com/you/app", "app"),
            ("github.com/me/tool", "tool"),
            ("dir:pc:/home/me", "~"),
            ("dir:mac:/Users/me", "~"),
            ("dir:pc:/srv/x", "/srv/x"),
        ]
        .into_iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect();
        disambiguate_names(&mut names);
        assert_eq!(names["github.com/me/app"], "me/app");
        assert_eq!(names["github.com/you/app"], "you/app");
        assert_eq!(names["github.com/me/tool"], "tool");
        assert_eq!(names["dir:pc:/home/me"], "~ (pc)");
        assert_eq!(names["dir:mac:/Users/me"], "~ (mac)");
        assert_eq!(names["dir:pc:/srv/x"], "/srv/x");
    }
}
