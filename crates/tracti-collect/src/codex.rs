//! Codex CLI rollouts: `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl`
//! (and `archived_sessions/`).
//!
//! Facts this parser relies on (see `docs/dev/data-sources.md`):
//! - The *first* `session_meta` line describes the file's own thread. A
//!   subagent's rollout then repeats its parent's history (and the parent's
//!   `session_meta`) up to `subagent_history_start_ordinal`; those copied
//!   lines must not be counted again.
//! - `token_usage_record` lines carry per-response usage with a unique
//!   `response_id` and the owning `thread_id`. Their sum equals the final
//!   `total_token_usage`. They are the primary source.
//! - `event_msg/token_count` lines carry cumulative totals (used as a
//!   fallback for older CLI versions without records) and `rate_limits`:
//!   plan-window usage (% used, window length, reset time, plan type).
//! - OpenAI `input_tokens` *includes* cached tokens; `output_tokens`
//!   includes reasoning tokens.
//! - `turn_context` lines name the model per turn.
//! - `~/.codex/session_index.jsonl` maps thread ids to thread names (titles).

use crate::util::{fill, max_ts, min_ts, parse_ts};
use chrono::{DateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use tracti_model::{
    IngestBatch, MeterReading, Provider, SessionKind, SessionObservation, TokenCounts, UsageEvent,
};

/// Per-file state carried between incremental passes.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Ctx {
    thread_id: Option<String>,
    account_id: Option<String>,
    history_start: Option<u64>,
    current_model: Option<String>,
    /// Recent turn id → model (bounded).
    #[serde(default)]
    turn_models: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    pending: VecDeque<PendingModel>,
    #[serde(default)]
    saw_records: bool,
    last_total: Option<OaiUsage>,
    /// Last emitted meter reading per window length: (used %, resets_at).
    #[serde(default)]
    last_meter: BTreeMap<u64, (f64, Option<i64>)>,
    #[serde(default)]
    last_plan: Option<String>,
}

/// Only metadata already emitted to the store. A later scan re-emits the
/// same key with a resolved model, so the store can revise it in place.
#[derive(Debug, Serialize, Deserialize)]
struct PendingModel {
    turn: String,
    event: UsageEvent,
    #[serde(skip)]
    batch_index: Option<usize>,
}

#[derive(Deserialize)]
struct Line {
    timestamp: Option<String>,
    ordinal: Option<u64>,
    #[serde(rename = "type")]
    ty: String,
    #[serde(default)]
    payload: serde_json::Value,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct OaiUsage {
    input_tokens: u64,
    cached_input_tokens: u64,
    cache_write_input_tokens: u64,
    output_tokens: u64,
    reasoning_output_tokens: u64,
}

impl OaiUsage {
    fn tokens(&self) -> TokenCounts {
        let cached = self.cached_input_tokens;
        let written = self.cache_write_input_tokens;
        TokenCounts {
            input: self.input_tokens.saturating_sub(cached + written),
            cache_read: cached,
            cache_write_short: written,
            cache_write_long: 0,
            output: self.output_tokens,
            reasoning: self.reasoning_output_tokens,
            web_search_requests: 0,
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SessionMeta {
    id: Option<String>,
    parent_thread_id: Option<String>,
    forked_from_id: Option<String>,
    creator_account_id: Option<String>,
    cwd: Option<String>,
    cli_version: Option<String>,
    agent_path: Option<String>,
    agent_nickname: Option<String>,
    subagent_history_start_ordinal: Option<u64>,
    git: Option<GitMeta>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct GitMeta {
    repository_url: Option<String>,
    branch: Option<String>,
}

#[derive(Deserialize)]
struct UsageRecord {
    thread_id: Option<String>,
    turn_id: Option<String>,
    response_id: Option<String>,
    usage: Option<OaiUsage>,
}

#[derive(Deserialize)]
struct RateWindow {
    used_percent: Option<f64>,
    window_minutes: Option<u64>,
    resets_at: Option<i64>,
}

const MAX_TURN_MODELS: usize = 256;

pub(crate) fn scan(
    path: &Path,
    offset: u64,
    ctx: serde_json::Value,
) -> anyhow::Result<crate::ScanOutput> {
    // A compressed rollout is read whole every time, so it starts from a
    // fresh context; its stable keys keep a re-read from double counting.
    let compressed = crate::is_compressed_jsonl(path);
    let mut ctx: Ctx = if ctx.is_null() || compressed {
        Ctx::default()
    } else {
        serde_json::from_value(ctx).unwrap_or_default()
    };
    let mut batch = IngestBatch::default();
    let mut obs = SessionObservation {
        provider: Some(Provider::Codex),
        ..Default::default()
    };
    let mut bad_lines = 0usize;

    let mut on_line = |raw: &[u8]| {
        let line: Line = match serde_json::from_slice(raw) {
            Ok(l) => l,
            Err(_) => {
                bad_lines += 1;
                return;
            }
        };
        let ts = line.timestamp.as_deref().and_then(parse_ts);
        let ordinal = line.ordinal.unwrap_or(u64::MAX);
        // Lines before this ordinal in a subagent rollout are the parent's copied history.
        let own_line = ctx.history_start.is_none_or(|start| ordinal >= start);

        match line.ty.as_str() {
            "session_meta" if ctx.thread_id.is_none() => {
                let Ok(meta) = serde_json::from_value::<SessionMeta>(line.payload) else {
                    return;
                };
                let Some(id) = meta.id.clone() else { return };
                ctx.thread_id = Some(id.clone());
                ctx.account_id = meta.creator_account_id.clone();
                ctx.history_start = meta.subagent_history_start_ordinal;
                obs.session_id = id;
                if let Some(parent) = meta.parent_thread_id.as_deref() {
                    obs.kind = Some(SessionKind::Subagent);
                    fill(&mut obs.parent_session_id, Some(parent));
                } else if let Some(src) = meta.forked_from_id.as_deref() {
                    obs.kind = Some(SessionKind::Continuation);
                    fill(&mut obs.parent_session_id, Some(src));
                } else {
                    obs.kind = Some(SessionKind::Main);
                }
                fill(
                    &mut obs.agent_name,
                    meta.agent_path
                        .as_deref()
                        .or(meta.agent_nickname.as_deref()),
                );
                fill(&mut obs.account_id, meta.creator_account_id.as_deref());
                fill(&mut obs.cwd, meta.cwd.as_deref());
                fill(&mut obs.tool_version, meta.cli_version.as_deref());
                if let Some(g) = &meta.git {
                    fill(&mut obs.git_remote, g.repository_url.as_deref());
                    fill(&mut obs.git_branch, g.branch.as_deref());
                }
                obs.first_ts = min_ts(obs.first_ts, ts);
            }
            "turn_context" if own_line => {
                let model = line.payload.get("model").and_then(|m| m.as_str());
                let turn = line.payload.get("turn_id").and_then(|t| t.as_str());
                if let Some(model) = model.filter(|m| !m.is_empty() && *m != "unknown") {
                    ctx.current_model = Some(model.to_string());
                    if let Some(turn) = turn {
                        ctx.pending.retain(|pending| {
                            if pending.turn != turn {
                                return true;
                            }
                            if let Some(i) = pending.batch_index {
                                batch.events[i].model = model.to_owned();
                            } else {
                                let mut corrected = pending.event.clone();
                                corrected.model = model.to_owned();
                                batch.events.push(corrected);
                            }
                            false
                        });
                        if ctx.turn_models.len() >= MAX_TURN_MODELS {
                            ctx.turn_models.pop_first();
                        }
                        ctx.turn_models.insert(turn.to_string(), model.to_string());
                    }
                }
                fill(
                    &mut obs.cwd,
                    line.payload.get("cwd").and_then(|c| c.as_str()),
                );
            }
            "token_usage_record" => {
                let Ok(rec) = serde_json::from_value::<UsageRecord>(line.payload) else {
                    return;
                };
                let (Some(thread), Some(resp), Some(usage), Some(ts)) =
                    (rec.thread_id, rec.response_id, rec.usage, ts)
                else {
                    return;
                };
                if ctx.thread_id.as_deref() != Some(thread.as_str()) {
                    return; // copied from the parent thread's history
                }
                // From here on, records are authoritative. Fallback deltas already
                // emitted for earlier turns stay: records are written *before*
                // their turn's token_count, so no response is counted twice.
                ctx.saw_records = true;
                // Never pin a new turn to the preceding turn's model. Older
                // rollouts without turn IDs still use the current context.
                let turn = rec.turn_id.filter(|id| !id.is_empty());
                let model = match &turn {
                    Some(id) if !ctx.turn_models.is_empty() => ctx.turn_models.get(id),
                    _ => ctx.current_model.as_ref(),
                }
                .cloned()
                .unwrap_or_else(|| "unknown".into());
                obs.first_ts = min_ts(obs.first_ts, Some(ts));
                obs.last_ts = max_ts(obs.last_ts, Some(ts));
                let event = UsageEvent {
                    key: format!("codex:{resp}"),
                    provider: Provider::Codex,
                    session_id: thread,
                    account_id: ctx.account_id.clone(),
                    ts,
                    model,
                    tokens: usage.tokens(),
                };
                if event.model == "unknown"
                    && let Some(turn) = turn
                {
                    if ctx.pending.len() >= MAX_TURN_MODELS {
                        ctx.pending.pop_front();
                    }
                    ctx.pending.push_back(PendingModel {
                        turn,
                        event: event.clone(),
                        batch_index: Some(batch.events.len()),
                    });
                }
                batch.events.push(event);
            }
            "event_msg" if own_line => {
                if line.payload.get("type").and_then(|t| t.as_str()) != Some("token_count") {
                    return;
                }
                let observed = ts.unwrap_or_else(Utc::now);
                read_rate_limits(&line.payload, &mut ctx, observed, &mut batch.meters);

                // Fallback for rollouts without per-response records.
                if ctx.saw_records {
                    return;
                }
                let Some(total) = line
                    .payload
                    .pointer("/info/total_token_usage")
                    .and_then(|v| serde_json::from_value::<OaiUsage>(v.clone()).ok())
                else {
                    return;
                };
                if ctx.last_total == Some(total) {
                    return; // repeated total: no new usage
                }
                let prev = ctx.last_total.unwrap_or_default();
                ctx.last_total = Some(total);
                let delta = total.tokens().saturating_sub(prev.tokens());
                let (Some(thread), Some(ts)) = (ctx.thread_id.clone(), ts) else {
                    return;
                };
                if delta.is_zero() {
                    return;
                }
                obs.first_ts = min_ts(obs.first_ts, Some(ts));
                obs.last_ts = max_ts(obs.last_ts, Some(ts));
                batch.events.push(UsageEvent {
                    key: format!("{}{ordinal}", fallback_prefix(&thread)),
                    provider: Provider::Codex,
                    session_id: thread,
                    account_id: ctx.account_id.clone(),
                    ts,
                    model: ctx
                        .current_model
                        .clone()
                        .unwrap_or_else(|| "unknown".into()),
                    tokens: delta,
                });
            }
            _ => {}
        }
    };
    let end = if compressed {
        crate::lines::for_each_line_zst(path, &mut on_line)?
    } else {
        crate::lines::for_each_line(path, offset, &mut on_line)?
    };

    if bad_lines > 0 {
        tracing::debug!(path = %path.display(), bad_lines, "skipped unparseable lines");
    }
    if obs.session_id.is_empty()
        && let Some(t) = &ctx.thread_id
    {
        obs.session_id = t.clone();
    }
    if !obs.session_id.is_empty() {
        batch.sessions.push(obs);
    }
    Ok(crate::ScanOutput {
        batch,
        end_offset: end,
        ctx: serde_json::to_value(&ctx)?,
    })
}

/// File name of Codex's thread-name index, under the Codex home.
pub const SESSION_INDEX: &str = "session_index.jsonl";

#[derive(Deserialize)]
struct IndexLine {
    id: Option<String>,
    thread_name: Option<String>,
}

/// `session_index.jsonl`: `{"id", "thread_name", "updated_at"}` per line; later lines win.
pub(crate) fn scan_index(path: &Path, offset: u64) -> anyhow::Result<crate::ScanOutput> {
    let mut titles: BTreeMap<String, String> = BTreeMap::new();
    let end = crate::lines::for_each_line(path, offset, |raw| {
        if let Ok(IndexLine {
            id: Some(id),
            thread_name: Some(name),
        }) = serde_json::from_slice(raw)
            && !name.is_empty()
        {
            titles.insert(id, name);
        }
    })?;
    let batch = IngestBatch {
        sessions: titles
            .into_iter()
            .map(|(id, title)| SessionObservation {
                provider: Some(Provider::Codex),
                session_id: id,
                title: Some(title),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    Ok(crate::ScanOutput {
        batch,
        end_offset: end,
        ctx: serde_json::Value::Null,
    })
}

fn fallback_prefix(thread: &str) -> String {
    format!("codex:fb:{thread}:")
}

fn read_rate_limits(
    payload: &serde_json::Value,
    ctx: &mut Ctx,
    observed: DateTime<Utc>,
    out: &mut Vec<MeterReading>,
) {
    let Some(rl) = payload.get("rate_limits").filter(|v| v.is_object()) else {
        return;
    };
    let plan = rl
        .get("plan_type")
        .and_then(|p| p.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    if plan.is_some() && plan != ctx.last_plan {
        // A new subscription can keep both the percentage and reset.
        ctx.last_meter.clear();
        ctx.last_plan.clone_from(&plan);
    }
    for key in ["primary", "secondary"] {
        let Some(w) = rl
            .get(key)
            .and_then(|v| serde_json::from_value::<RateWindow>(v.clone()).ok())
        else {
            continue;
        };
        let (Some(used), Some(minutes)) = (w.used_percent, w.window_minutes) else {
            continue;
        };
        if ctx.last_meter.get(&minutes) == Some(&(used, w.resets_at)) {
            continue;
        }
        ctx.last_meter.insert(minutes, (used, w.resets_at));
        out.push(MeterReading {
            provider: Provider::Codex,
            account_id: ctx.account_id.clone(),
            window_minutes: minutes,
            scope: String::new(),
            used_percent: used,
            resets_at: w.resets_at.and_then(|s| Utc.timestamp_opt(s, 0).single()),
            observed_at: observed,
            plan: plan.clone(),
            source: "codex_log".into(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write(dir: &Path, lines: &[&str]) -> std::path::PathBuf {
        let p = dir.join("rollout.jsonl");
        let mut f = std::fs::File::create(&p).unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
        p
    }

    const META: &str = r#"{"timestamp":"2026-12-01T10:00:00Z","ordinal":0,"type":"session_meta","payload":{"id":"T1","creator_account_id":"A1","cwd":"/w/repo","cli_version":"0.172.0","git":{"repository_url":"https://github.com/me/repo.git"}}}"#;
    const TURN: &str = r#"{"timestamp":"2026-12-01T10:00:01Z","ordinal":1,"type":"turn_context","payload":{"turn_id":"U1","model":"gpt-6.2-sol","cwd":"/w/repo"}}"#;

    #[test]
    fn context_after_multiple_records_resolves_only_its_own_turn_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(
            dir.path(),
            &[
                META,
                r#"{"timestamp":"2026-12-01T10:00:02Z","type":"token_usage_record","payload":{"thread_id":"T1","turn_id":"U1","response_id":"r1","usage":{"input_tokens":1}}}"#,
                r#"{"timestamp":"2026-12-01T10:00:03Z","type":"token_usage_record","payload":{"thread_id":"T1","turn_id":"U2","response_id":"r2","usage":{"input_tokens":2}}}"#,
                r#"{"timestamp":"2026-12-01T10:00:04Z","type":"token_usage_record","payload":{"thread_id":"T1","turn_id":"U1","response_id":"r3","usage":{"input_tokens":3}}}"#,
                TURN,
            ],
        );
        let out = scan(&p, 0, serde_json::Value::Null).unwrap();
        let rows: Vec<_> = out
            .batch
            .events
            .iter()
            .map(|e| (e.model.as_str(), e.tokens.input))
            .collect();
        assert_eq!(
            rows,
            [("gpt-6.2-sol", 1), ("unknown", 2), ("gpt-6.2-sol", 3)]
        );
        assert_eq!(out.ctx["pending"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_new_plan_with_the_same_usage_is_emitted_once() {
        let mut ctx = Ctx::default();
        let mut out = Vec::new();
        for plan in ["plus", "plus", "prolite", "prolite", "plus"] {
            let event = serde_json::json!({"rate_limits":{"plan_type":plan,
                "primary":{"used_percent":5.0,"window_minutes":300,"resets_at":1796496387}}});
            read_rate_limits(&event, &mut ctx, Utc::now(), &mut out);
            ctx = serde_json::from_value(serde_json::to_value(ctx).unwrap()).unwrap();
        }
        assert_eq!(
            out.iter()
                .map(|m| m.plan.as_deref().unwrap())
                .collect::<Vec<_>>(),
            ["plus", "prolite", "plus"]
        );
    }

    #[test]
    fn records_are_primary_and_normalize_cached_input() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(
            dir.path(),
            &[
                META,
                TURN,
                r#"{"timestamp":"2026-12-01T10:00:02Z","ordinal":2,"type":"token_usage_record","payload":{"thread_id":"T1","turn_id":"U1","response_id":"resp_1","usage":{"input_tokens":1000,"cached_input_tokens":600,"cache_write_input_tokens":0,"output_tokens":50,"reasoning_output_tokens":20}}}"#,
                r#"{"timestamp":"2026-12-01T10:00:03Z","ordinal":3,"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":600,"output_tokens":50}},"rate_limits":{"plan_type":"plus","primary":{"used_percent":23.0,"window_minutes":300,"resets_at":1796496387},"secondary":{"used_percent":83.0,"window_minutes":10080,"resets_at":1796889149}}}}"#,
                r#"{"timestamp":"2026-12-01T10:00:04Z","ordinal":4,"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":600,"output_tokens":50}},"rate_limits":{"plan_type":"plus","primary":{"used_percent":23.0,"window_minutes":300,"resets_at":1796496387}}}}"#,
            ],
        );
        let out = scan(&p, 0, serde_json::Value::Null).unwrap();
        assert_eq!(
            out.batch.events.len(),
            1,
            "token_count must not double count"
        );
        let e = &out.batch.events[0];
        assert_eq!(e.key, "codex:resp_1");
        assert_eq!(e.model, "gpt-6.2-sol");
        assert_eq!(e.account_id.as_deref(), Some("A1"));
        assert_eq!(
            (
                e.tokens.input,
                e.tokens.cache_read,
                e.tokens.output,
                e.tokens.reasoning
            ),
            (400, 600, 50, 20)
        );
        assert_eq!(
            out.batch.meters.len(),
            2,
            "unchanged readings are not repeated"
        );
        assert_eq!(out.batch.meters[0].plan.as_deref(), Some("plus"));
        let s = &out.batch.sessions[0];
        assert_eq!(s.session_id, "T1");
        assert_eq!(
            s.git_remote.as_deref(),
            Some("https://github.com/me/repo.git")
        );
        assert_eq!(s.kind, Some(SessionKind::Main));
    }

    #[test]
    fn a_compressed_rollout_gives_the_same_records_as_the_plain_one() {
        let dir = tempfile::tempdir().unwrap();
        // Fallback deltas (no records), as in older rollouts; Codex writes the
        // compressed file without a final newline.
        let lines = [
            META,
            TURN,
            r#"{"timestamp":"2026-12-01T10:00:02Z","ordinal":2,"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":10}}}}"#,
            r#"{"timestamp":"2026-12-01T10:00:03Z","ordinal":3,"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":250,"cached_input_tokens":90,"output_tokens":30}}}}"#,
        ];
        let plain = write(dir.path(), &lines);
        let zst = dir.path().join("rollout.jsonl.zst");
        std::fs::write(
            &zst,
            zstd::stream::encode_all(lines.join("\n").as_bytes(), 0).unwrap(),
        )
        .unwrap();

        let a = scan(&plain, 0, serde_json::Value::Null).unwrap();
        // A cursor and context left by an earlier pass are ignored: the file
        // is read whole from a fresh context.
        let b = scan(&zst, 7, a.ctx.clone()).unwrap();
        let summary = |o: &crate::ScanOutput| {
            o.batch
                .events
                .iter()
                .map(|e| (e.key.clone(), e.tokens))
                .collect::<Vec<_>>()
        };
        assert_eq!(summary(&a).len(), 2);
        assert_eq!(summary(&a), summary(&b), "same keys, same tokens");
        assert_eq!(b.batch.sessions[0].session_id, "T1");
        assert_eq!(b.end_offset, std::fs::metadata(&zst).unwrap().len());
    }

    #[test]
    fn session_index_gives_titles() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(SESSION_INDEX);
        std::fs::write(&p, "{\"id\":\"T1\",\"thread_name\":\"Old\"}\n{\"id\":\"T1\",\"thread_name\":\"Audit the parser\"}\n").unwrap();
        let out = crate::scan_file(Provider::Codex, &p, 0, serde_json::Value::Null).unwrap();
        assert_eq!(out.batch.sessions.len(), 1);
        assert_eq!(
            out.batch.sessions[0].title.as_deref(),
            Some("Audit the parser")
        );
        assert!(out.batch.events.is_empty());
    }

    #[test]
    fn subagent_rollout_skips_copied_parent_history() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(
            dir.path(),
            &[
                r#"{"timestamp":"2026-12-01T10:00:00Z","ordinal":0,"type":"session_meta","payload":{"id":"CHILD","parent_thread_id":"PARENT","agent_path":"/root/lit_search","creator_account_id":"A1","cwd":"/w","subagent_history_start_ordinal":3}}"#,
                r#"{"timestamp":"2026-12-01T09:00:00Z","ordinal":1,"type":"session_meta","payload":{"id":"PARENT","cwd":"/w"}}"#,
                r#"{"timestamp":"2026-12-01T09:00:01Z","ordinal":2,"type":"token_usage_record","payload":{"thread_id":"PARENT","response_id":"resp_parent","usage":{"input_tokens":999,"output_tokens":9}}}"#,
                r#"{"timestamp":"2026-12-01T10:00:05Z","ordinal":3,"type":"token_usage_record","payload":{"thread_id":"CHILD","response_id":"resp_child","usage":{"input_tokens":10,"output_tokens":1}}}"#,
            ],
        );
        let out = scan(&p, 0, serde_json::Value::Null).unwrap();
        assert_eq!(out.batch.events.len(), 1);
        assert_eq!(out.batch.events[0].session_id, "CHILD");
        let s = &out.batch.sessions[0];
        assert_eq!(s.kind, Some(SessionKind::Subagent));
        assert_eq!(s.parent_session_id.as_deref(), Some("PARENT"));
        assert_eq!(s.agent_name.as_deref(), Some("/root/lit_search"));
    }

    #[test]
    fn fallback_deltas_until_records_appear() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(
            dir.path(),
            &[
                META,
                TURN,
                r#"{"timestamp":"2026-12-01T10:00:02Z","ordinal":2,"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":10}}}}"#,
                r#"{"timestamp":"2026-12-01T10:00:03Z","ordinal":3,"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":10}}}}"#,
                r#"{"timestamp":"2026-12-01T10:00:04Z","ordinal":4,"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":250,"cached_input_tokens":90,"output_tokens":30}}}}"#,
            ],
        );
        let out = scan(&p, 0, serde_json::Value::Null).unwrap();
        let sum = out
            .batch
            .events
            .iter()
            .fold(TokenCounts::default(), |a, e| a + e.tokens);
        assert_eq!(out.batch.events.len(), 2);
        assert_eq!((sum.input, sum.cache_read, sum.output), (160, 90, 30));
        assert!(out.batch.events[0].key.starts_with("codex:fb:T1:"));

        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        writeln!(f, r#"{{"timestamp":"2026-12-01T10:00:05Z","ordinal":5,"type":"token_usage_record","payload":{{"thread_id":"T1","response_id":"resp_9","usage":{{"input_tokens":5,"output_tokens":1}}}}}}"#).unwrap();
        writeln!(f, r#"{{"timestamp":"2026-12-01T10:00:06Z","ordinal":6,"type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":255,"cached_input_tokens":90,"output_tokens":31}}}}}}}}"#).unwrap();
        let out2 = scan(&p, out.end_offset, out.ctx).unwrap();
        assert_eq!(
            out2.batch.events.len(),
            1,
            "only the record; its token_count is not a fallback"
        );
        assert_eq!(out2.batch.events[0].key, "codex:resp_9");
    }
}
