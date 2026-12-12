//! Claude Code transcripts: `~/.claude/projects/<dir>/<session>.jsonl` and
//! subagent transcripts `…/<session>/subagents/agent-<id>.jsonl`.
//!
//! Facts this parser relies on (see `docs/dev/data-sources.md`):
//! - Usage is on `type: "assistant"` lines, in `message.usage`.
//! - One API response is written as several lines (one per content block)
//!   sharing `message.id` + `requestId`. Early copies may carry zero
//!   placeholders, so duplicates merge field-wise by maximum.
//! - `message.model == "<synthetic>"` lines are local and carry no real usage.
//! - `session-owner` lines name the account (`accountUuid`) of a session.
//! - `cost-state` lines carry Claude Code's own running cost estimate.
//! - `continued-in` / `derived-from` lines link sessions (resume, compaction).

use crate::util::{contains, fill, max_ts, min_ts, parse_ts};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use tracti_model::{
    IngestBatch, Provider, SessionKind, SessionObservation, TokenCounts, UsageEvent,
};

/// Per-file state carried between incremental passes.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Ctx {
    /// Session id → account id, from `session-owner` lines.
    #[serde(default)]
    owners: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Line<'a> {
    #[serde(rename = "type", borrow)]
    ty: Option<&'a str>,
    session_id: Option<String>,
    agent_id: Option<String>,
    #[serde(default)]
    is_sidechain: bool,
    timestamp: Option<String>,
    cwd: Option<String>,
    git_branch: Option<String>,
    version: Option<String>,
    request_id: Option<String>,
    uuid: Option<String>,
    message: Option<Message>,
    // session-owner
    account_uuid: Option<String>,
    // cost-state
    #[serde(rename = "totalCostUSD")]
    total_cost_usd: Option<f64>,
    // continued-in
    continued_in_session_id: Option<String>,
    // derived-from
    sessions: Option<Vec<DerivedFrom>>,
    // titles
    ai_title: Option<String>,
    custom_title: Option<String>,
    agent_name: Option<String>,
}

#[derive(Deserialize)]
struct DerivedFrom {
    id: Option<String>,
}

#[derive(Deserialize)]
struct Message {
    id: Option<String>,
    model: Option<String>,
    usage: Option<Usage>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Usage {
    input_tokens: u64,
    output_tokens: u64,
    cache_read_input_tokens: u64,
    cache_creation_input_tokens: u64,
    cache_creation: Option<CacheCreation>,
    output_tokens_details: Option<OutputDetails>,
    server_tool_use: Option<ServerToolUse>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CacheCreation {
    ephemeral_5m_input_tokens: u64,
    ephemeral_1h_input_tokens: u64,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct OutputDetails {
    thinking_tokens: u64,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ServerToolUse {
    web_search_requests: u64,
}

impl Usage {
    fn tokens(&self) -> TokenCounts {
        let (mut short, long) = match &self.cache_creation {
            Some(c) => (c.ephemeral_5m_input_tokens, c.ephemeral_1h_input_tokens),
            None => (self.cache_creation_input_tokens, 0),
        };
        // If the TTL breakdown does not account for every written token,
        // count the remainder at the (cheaper, default) short TTL.
        short += self
            .cache_creation_input_tokens
            .saturating_sub(short + long);
        TokenCounts {
            input: self.input_tokens,
            cache_read: self.cache_read_input_tokens,
            cache_write_short: short,
            cache_write_long: long,
            output: self.output_tokens,
            reasoning: self
                .output_tokens_details
                .as_ref()
                .map_or(0, |d| d.thinking_tokens),
            web_search_requests: self
                .server_tool_use
                .as_ref()
                .map_or(0, |s| s.web_search_requests),
        }
    }
}

/// Markers of lines worth parsing; everything else is skipped unparsed.
const MARKERS: &[&[u8]] = &[
    b"\"usage\"",
    b"\"session-owner\"",
    b"\"cost-state\"",
    b"\"continued-in\"",
    b"\"derived-from\"",
    b"\"ai-title\"",
    b"\"custom-title\"",
    b"\"agent-name\"",
];

pub(crate) fn scan(
    path: &Path,
    offset: u64,
    ctx: serde_json::Value,
) -> anyhow::Result<crate::ScanOutput> {
    let mut ctx: Ctx = if ctx.is_null() {
        Ctx::default()
    } else {
        serde_json::from_value(ctx).unwrap_or_default()
    };
    let mut events: HashMap<String, UsageEvent> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut sessions: BTreeMap<String, SessionObservation> = BTreeMap::new();
    // Requests preceding the first owner belong to that first owner,
    // even if a different login appears later in the same pass.
    let mut first_owners = BTreeMap::new();
    let mut bad_lines = 0usize;

    let end = crate::lines::for_each_line(path, offset, |raw| {
        if !MARKERS.iter().any(|m| contains(raw, m)) {
            return;
        }
        let line: Line = match serde_json::from_slice(raw) {
            Ok(l) => l,
            Err(_) => {
                bad_lines += 1;
                return;
            }
        };
        let Some(ty) = line.ty else { return };
        let Some(base_session) = line.session_id.clone() else {
            return;
        };
        let ts = line.timestamp.as_deref().and_then(parse_ts);

        // Subagent transcripts carry the parent's sessionId plus their own agentId.
        let (session_id, parent) = match (&line.agent_id, line.is_sidechain) {
            (Some(agent), true) => (
                format!("{base_session}/agent-{agent}"),
                Some(base_session.clone()),
            ),
            _ => (base_session.clone(), None),
        };

        let obs = sessions
            .entry(session_id.clone())
            .or_insert_with(|| SessionObservation {
                provider: Some(Provider::Claude),
                session_id: session_id.clone(),
                ..Default::default()
            });
        if let Some(p) = &parent {
            obs.kind = Some(SessionKind::Subagent);
            fill(&mut obs.parent_session_id, Some(p));
            fill(
                &mut obs.agent_name,
                line.agent_id
                    .as_deref()
                    .map(|a| format!("agent-{a}"))
                    .as_deref(),
            );
        }

        match ty {
            "assistant" => {
                let Some(msg) = &line.message else { return };
                let Some(usage) = &msg.usage else { return };
                let model = msg.model.clone().unwrap_or_else(|| "unknown".into());
                if model == "<synthetic>" {
                    return;
                }
                let Some(ts) = ts else { return };
                fill(&mut obs.cwd, line.cwd.as_deref());
                fill(
                    &mut obs.git_branch,
                    line.git_branch.as_deref().filter(|b| *b != "HEAD"),
                );
                fill(&mut obs.tool_version, line.version.as_deref());
                obs.first_ts = min_ts(obs.first_ts, Some(ts));
                obs.last_ts = max_ts(obs.last_ts, Some(ts));

                let key = match (&msg.id, &line.request_id) {
                    (Some(m), Some(r)) => format!("claude:{m}:{r}"),
                    (Some(m), None) => format!("claude:{m}"),
                    (None, _) => match &line.uuid {
                        Some(u) => format!("claude:line:{u}"),
                        None => return,
                    },
                };
                let account_id = ctx.owners.get(&base_session).cloned();
                let tokens = usage.tokens();
                match events.get_mut(&key) {
                    Some(e) => {
                        if tracti_model::preferred_model(&e.model, &model) != e.model {
                            e.model = model;
                        }
                        e.tokens = e.tokens.max(tokens);
                        e.ts = e.ts.min(ts);
                    }
                    None => {
                        order.push(key.clone());
                        events.insert(
                            key.clone(),
                            UsageEvent {
                                key,
                                provider: Provider::Claude,
                                session_id: session_id.clone(),
                                account_id,
                                ts,
                                model,
                                tokens,
                            },
                        );
                    }
                }
            }
            "session-owner" => {
                if let Some(acct) = line.account_uuid.filter(|a| !a.is_empty()) {
                    first_owners
                        .entry(base_session.clone())
                        .or_insert_with(|| acct.clone());
                    ctx.owners.insert(base_session.clone(), acct.clone());
                    fill(&mut obs.account_id, Some(&acct));
                }
            }
            "cost-state" => {
                if let Some(c) = line.total_cost_usd {
                    obs.reported_cost_usd =
                        Some(obs.reported_cost_usd.map_or(c, |p: f64| p.max(c)));
                }
            }
            "derived-from" => {
                if let Some(src) = line
                    .sessions
                    .iter()
                    .flatten()
                    .filter_map(|s| s.id.as_deref())
                    .find(|id| *id != base_session)
                {
                    obs.kind.get_or_insert(SessionKind::Continuation);
                    fill(&mut obs.parent_session_id, Some(src));
                }
            }
            "continued-in" => {
                if let Some(next) = line.continued_in_session_id.filter(|n| *n != base_session) {
                    let next_obs =
                        sessions
                            .entry(next.clone())
                            .or_insert_with(|| SessionObservation {
                                provider: Some(Provider::Claude),
                                session_id: next.clone(),
                                ..Default::default()
                            });
                    next_obs.kind.get_or_insert(SessionKind::Continuation);
                    fill(&mut next_obs.parent_session_id, Some(&base_session));
                }
            }
            "custom-title" => {
                if let Some(t) = line.custom_title.filter(|t| !t.is_empty()) {
                    obs.title = Some(t); // user-set titles win
                }
            }
            "ai-title" => fill(&mut obs.title, line.ai_title.as_deref()),
            "agent-name" => fill(&mut obs.agent_name, line.agent_name.as_deref()),
            _ => {}
        }
    })?;

    if bad_lines > 0 {
        tracing::debug!(path = %path.display(), bad_lines, "skipped unparseable lines");
    }

    // Events seen before their session-owner line in this pass get the owner now.
    let mut batch = IngestBatch::default();
    for key in order {
        let mut e = events.remove(&key).expect("ordered key present");
        if e.account_id.is_none() {
            let base = e.session_id.split('/').next().unwrap_or(&e.session_id);
            e.account_id = first_owners.get(base).cloned();
        }
        batch.events.push(e);
    }
    for (_, mut obs) in sessions {
        if obs.account_id.is_none() {
            let base = obs
                .session_id
                .split('/')
                .next()
                .unwrap_or(&obs.session_id)
                .to_string();
            obs.account_id = first_owners
                .get(&base)
                .or_else(|| ctx.owners.get(&base))
                .cloned();
        }
        batch.sessions.push(obs);
    }

    Ok(crate::ScanOutput {
        batch,
        end_offset: end,
        ctx: serde_json::to_value(&ctx)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn assistant(msg: &str, req: &str, model: &str, usage: &str, ts: &str) -> String {
        format!(
            r#"{{"type":"assistant","sessionId":"S1","cwd":"/w/repo","gitBranch":"main","timestamp":"{ts}","requestId":"{req}","uuid":"u-{msg}-{req}","message":{{"id":"{msg}","model":"{model}","usage":{usage}}}}}"#
        )
    }

    fn write(dir: &Path, name: &str, lines: &[String]) -> std::path::PathBuf {
        let p = dir.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let mut f = std::fs::File::create(&p).unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
        p
    }

    #[test]
    fn dedups_repeated_lines_by_max_and_reads_cache_ttls() {
        let dir = tempfile::tempdir().unwrap();
        let zero = r#"{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}"#;
        let real = r#"{"input_tokens":4,"output_tokens":3700,"cache_read_input_tokens":319881,"cache_creation_input_tokens":29,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":29},"output_tokens_details":{"thinking_tokens":100},"server_tool_use":{"web_search_requests":2}}"#;
        let p = write(
            dir.path(),
            "s.jsonl",
            &[
                r#"{"type":"session-owner","accountUuid":"acct-1","sessionId":"S1"}"#.into(),
                r#"{"type":"user","sessionId":"S1","message":{"role":"user","content":"hello usage"}}"#.into(),
                assistant("m1", "r1", "claude-opus-5-5", zero, "2026-12-01T10:00:00Z"),
                assistant("m1", "r1", "claude-opus-5-5", real, "2026-12-01T10:00:01Z"),
                assistant("m1", "r1", "claude-opus-5-5", real, "2026-12-01T10:00:02Z"),
                assistant("m2", "r2", "<synthetic>", real, "2026-12-01T10:00:03Z"),
                r#"{"type":"cost-state","sessionId":"S1","totalCostUSD":1.5}"#.into(),
                r#"{"type":"ai-title","aiTitle":"Fix the thing","sessionId":"S1"}"#.into(),
            ],
        );
        let out = scan(&p, 0, serde_json::Value::Null).unwrap();
        assert_eq!(out.batch.events.len(), 1);
        let e = &out.batch.events[0];
        assert_eq!(e.key, "claude:m1:r1");
        assert_eq!(e.account_id.as_deref(), Some("acct-1"));
        assert_eq!(e.ts, parse_ts("2026-12-01T10:00:00Z").unwrap());
        assert_eq!(
            e.tokens,
            TokenCounts {
                input: 4,
                cache_read: 319_881,
                cache_write_short: 0,
                cache_write_long: 29,
                output: 3700,
                reasoning: 100,
                web_search_requests: 2,
            }
        );
        let s = &out.batch.sessions[0];
        assert_eq!(s.cwd.as_deref(), Some("/w/repo"));
        assert_eq!(s.git_branch.as_deref(), Some("main"));
        assert_eq!(s.reported_cost_usd, Some(1.5));
        assert_eq!(s.title.as_deref(), Some("Fix the thing"));
        assert_eq!(out.end_offset, std::fs::metadata(&p).unwrap().len());
    }

    #[test]
    fn cache_creation_without_breakdown_counts_as_short_ttl() {
        let u: Usage =
            serde_json::from_str(r#"{"input_tokens":1,"cache_creation_input_tokens":50}"#).unwrap();
        let t = u.tokens();
        assert_eq!((t.cache_write_short, t.cache_write_long), (50, 0));
    }

    #[test]
    fn subagent_lines_become_child_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let usage = r#"{"input_tokens":10,"output_tokens":5}"#;
        let line = format!(
            r#"{{"type":"assistant","isSidechain":true,"agentId":"abc","sessionId":"P1","cwd":"/w","timestamp":"2026-12-01T10:00:00Z","requestId":"r","message":{{"id":"m","model":"claude-haiku-5-5","usage":{usage}}}}}"#
        );
        let p = write(dir.path(), "P1/subagents/agent-abc.jsonl", &[line]);
        let out = scan(&p, 0, serde_json::Value::Null).unwrap();
        assert_eq!(out.batch.events[0].session_id, "P1/agent-abc");
        let s = &out.batch.sessions[0];
        assert_eq!(s.kind, Some(SessionKind::Subagent));
        assert_eq!(s.parent_session_id.as_deref(), Some("P1"));
    }

    #[test]
    fn continued_in_links_sessions_and_resume_keeps_owner() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(
            dir.path(),
            "a.jsonl",
            &[
                r#"{"type":"session-owner","accountUuid":"acct-9","sessionId":"OLD"}"#.into(),
                r#"{"type":"continued-in","sessionId":"OLD","continuedInSessionId":"NEW"}"#.into(),
            ],
        );
        let out = scan(&p, 0, serde_json::Value::Null).unwrap();
        let new = out
            .batch
            .sessions
            .iter()
            .find(|s| s.session_id == "NEW")
            .unwrap();
        assert_eq!(new.parent_session_id.as_deref(), Some("OLD"));
        assert_eq!(new.kind, Some(SessionKind::Continuation));

        // Append a usage line; the second pass must remember the owner via ctx.
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        let mut l = assistant(
            "m9",
            "r9",
            "claude-opus-5-5",
            r#"{"input_tokens":1,"output_tokens":1}"#,
            "2026-12-02T00:00:00Z",
        );
        l = l.replace("\"S1\"", "\"OLD\"");
        writeln!(f, "{l}").unwrap();
        let out2 = scan(&p, out.end_offset, out.ctx).unwrap();
        assert_eq!(out2.batch.events.len(), 1);
        assert_eq!(out2.batch.events[0].account_id.as_deref(), Some("acct-9"));
    }
}
