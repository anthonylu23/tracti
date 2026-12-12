//! Antigravity CLI (`agy`): `~/.gemini/antigravity-cli/`.
//!
//! Facts this parser relies on (see `docs/dev/data-sources.md`):
//! - Each conversation is a SQLite database `conversations/<cascade id>.db`
//!   (WAL mode). Its `steps` rows of `step_type = 15` are model generations;
//!   their `metadata` protobuf carries the creation time (field 1, a
//!   `Timestamp`) and the usage message (field 9).
//! - Usage message: 1 model enum, 2 uncached input tokens, 3 output tokens
//!   (thinking + response), 5 cached input tokens (absent when none),
//!   7 response id (unique per generation), 9 thinking tokens, 10 response
//!   tokens. Input and cached input are disjoint.
//! - `gen_metadata` rows repeat the usage (field 1.4) with the model id
//!   (field 1.19, e.g. `gemini-4-neon`); a generation is joined to its model
//!   by response id.
//! - `trajectory_metadata_blob` (`id = 'main'`): field 1.1 is the workspace
//!   URI, field 2 the creation time.
//! - `conversation_summaries.db` lists every conversation with its title,
//!   workspace URIs, agent name and parent conversation.
//! - No account is recorded here: it comes from agy's own logs at scan time
//!   ([`crate::accounts::detect_antigravity`]), and usage without one is
//!   assigned to it. Plan quota comes from `agy usage --json`
//!   ([`crate::plan_meters::antigravity`]).
//!
//! Databases are read-only here. Rows are updated in place, so there is no
//! byte offset to resume from: a pass reads the generations after the last
//! one seen, plus every generation not yet final (kept in the per-file
//! context). A generation shows status 8 with no usage for a moment before
//! it completes (status 3, with usage), and a failed one stays at 8: neither
//! can be told apart when read, so both are re-read until final.

use crate::util::{max_ts, min_ts};
use chrono::{DateTime, TimeZone, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use tracti_model::{
    IngestBatch, Provider, SessionKind, SessionObservation, TokenCounts, UsageEvent,
};

/// File name of the conversation index, under the Antigravity root.
pub const SUMMARIES: &str = "conversation_summaries.db";
/// Directory of per-conversation databases, under the Antigravity root.
pub const CONVERSATIONS: &str = "conversations";

/// `steps.step_type` of a model generation.
const GENERATION_STEP: i64 = 15;

/// Most generations re-read on every pass while not final. Failed
/// generations stay pending for good; past this many, the oldest are dropped.
const MAX_PENDING: usize = 64;

/// `steps.status` values after which a generation with usage is complete:
/// 3 (done) and 6 (seen once, with usage). Running (0–2) and 8 (briefly
/// before done; also failed) are not.
fn is_final(status: i64) -> bool {
    matches!(status, 3..=7)
}

/// Per-file state carried between passes.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Ctx {
    /// First step index not read yet.
    #[serde(default)]
    next_idx: i64,
    /// Generations read before but not final yet: read again each pass.
    #[serde(default)]
    pending: BTreeSet<i64>,
    /// Final usage already emitted with only a placeholder. Watch for
    /// gen_metadata arriving separately without re-emitting on every pass.
    #[serde(default)]
    unidentified: BTreeSet<i64>,
    /// Model enum → model id, learned from `gen_metadata`.
    #[serde(default)]
    models: BTreeMap<u64, String>,
}

fn open(path: &Path) -> anyhow::Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_millis(500))?;
    Ok(conn)
}

/// Size of the database plus its write-ahead log: the scan cursor's "offset".
/// It only has to tell the scanner that the file was seen.
fn db_len(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |m| m.len())
}

pub(crate) fn scan_conversation(
    path: &Path,
    ctx: serde_json::Value,
) -> anyhow::Result<crate::ScanOutput> {
    let mut ctx: Ctx = if ctx.is_null() {
        Ctx::default()
    } else {
        serde_json::from_value(ctx).unwrap_or_default()
    };
    let conn = open(path)?;
    let file_id = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let session_id: String = conn
        .query_row("SELECT cascade_id FROM trajectory_meta LIMIT 1", [], |r| {
            r.get::<_, Option<String>>(0)
        })
        .optional()?
        .flatten()
        .filter(|s| !s.is_empty())
        .unwrap_or(file_id);

    let mut obs = SessionObservation {
        provider: Some(Provider::Antigravity),
        session_id: session_id.clone(),
        ..Default::default()
    };
    if let Some(blob) = conn
        .query_row(
            "SELECT data FROM trajectory_metadata_blob WHERE id = 'main'",
            [],
            |r| r.get::<_, Option<Vec<u8>>>(0),
        )
        .optional()?
        .flatten()
    {
        let msg = pb::Msg::new(&blob);
        obs.cwd = pick_workspace(msg.all_msgs(1).filter_map(|w| w.str(1)));
        obs.first_ts = msg.msg(2).and_then(|t| timestamp(&t));
    }

    // Response id → model id, and model enum → model id.
    let mut by_response: BTreeMap<String, String> = BTreeMap::new();
    {
        let mut stmt = conn.prepare("SELECT data FROM gen_metadata")?;
        let rows = stmt.query_map([], |r| r.get::<_, Option<Vec<u8>>>(0))?;
        for blob in rows.flatten().flatten() {
            let Some(gen_msg) = pb::Msg::new(&blob).msg(1) else {
                continue;
            };
            let Some(model) = gen_msg.str(19).filter(|m| !m.is_empty()) else {
                continue;
            };
            if let Some(usage) = gen_msg.msg(4) {
                if let Some(e) = usage.varint(1) {
                    ctx.models.insert(e, model.to_string());
                }
                if let Some(resp) = usage.str(7) {
                    by_response.insert(resp.to_string(), model.to_string());
                }
            }
        }
    }

    let mut batch = IngestBatch::default();
    let mut last_idx = ctx.next_idx - 1;
    let row = |r: &rusqlite::Row<'_>| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, Option<Vec<u8>>>(2)?,
        ))
    };
    let mut rows = Vec::new();
    {
        let mut one = conn
            .prepare("SELECT idx, status, metadata FROM steps WHERE step_type = ?1 AND idx = ?2")?;
        for &idx in ctx.pending.union(&ctx.unidentified) {
            rows.extend(one.query_row((GENERATION_STEP, idx), row).optional()?);
        }
        let mut after = conn.prepare(
            "SELECT idx, status, metadata FROM steps WHERE step_type = ?1 AND idx >= ?2 ORDER BY idx",
        )?;
        for r in after.query_map((GENERATION_STEP, ctx.next_idx), row)? {
            rows.push(r?);
        }
    }
    let mut pending = BTreeSet::new();
    let mut unidentified = BTreeSet::new();
    for (idx, status, blob) in rows {
        last_idx = last_idx.max(idx);
        let md = pb::Msg::new(blob.as_deref().unwrap_or_default());
        let usage = md.msg(9);
        let resp = usage.and_then(|u| u.str(7)).filter(|r| !r.is_empty());
        let ts = md.msg(1).and_then(|t| timestamp(&t));
        if !(resp.is_some() && ts.is_some() && is_final(status)) {
            // Not final: read it again next pass. If it has usage already,
            // it is emitted now too (the store merges repeats).
            pending.insert(idx);
        }
        let (Some(usage), Some(resp), Some(ts)) = (usage, resp, ts) else {
            continue;
        };
        let identified = by_response
            .get(resp)
            .or_else(|| usage.varint(1).and_then(|e| ctx.models.get(&e)));
        if is_final(status) && identified.is_none() {
            unidentified.insert(idx);
            if ctx.unidentified.contains(&idx) {
                continue;
            }
        }
        let model = identified
            .cloned()
            .unwrap_or_else(|| match usage.varint(1) {
                Some(e) => format!("antigravity-model-{e}"),
                None => "unknown".into(),
            });
        let output = usage.varint(3).unwrap_or(0);
        let tokens = TokenCounts {
            input: usage.varint(2).unwrap_or(0),
            cache_read: usage.varint(5).unwrap_or(0),
            output,
            reasoning: usage.varint(9).unwrap_or(0).min(output),
            ..Default::default()
        };
        obs.first_ts = min_ts(obs.first_ts, Some(ts));
        obs.last_ts = max_ts(obs.last_ts, Some(ts));
        batch.events.push(UsageEvent {
            key: format!("antigravity:{session_id}:{resp}"),
            provider: Provider::Antigravity,
            session_id: session_id.clone(),
            account_id: None,
            ts,
            model,
            tokens,
        });
    }
    while pending.len() > MAX_PENDING {
        pending.pop_first();
    }
    ctx.pending = pending;
    while unidentified.len() > MAX_PENDING {
        unidentified.pop_first();
    }
    ctx.unidentified = unidentified;
    ctx.next_idx = last_idx + 1;
    batch.sessions.push(obs);
    Ok(crate::ScanOutput {
        batch,
        end_offset: db_len(path),
        ctx: serde_json::to_value(&ctx)?,
    })
}

/// `conversation_summaries.db`: titles, workspaces and parents of every
/// conversation. Small; re-read whole on each change.
pub(crate) fn scan_summaries(path: &Path) -> anyhow::Result<crate::ScanOutput> {
    let conn = open(path)?;
    let mut stmt = conn.prepare(
        "SELECT conversation_id, title, workspace_uris, agent_name, parent_conversation_id
         FROM conversation_summaries",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, Option<String>>(4)?,
        ))
    })?;
    let mut batch = IngestBatch::default();
    for row in rows {
        let (id, title, uris, agent, parent) = row?;
        if id.is_empty() {
            continue;
        }
        let nonempty = |s: Option<String>| s.filter(|s| !s.is_empty());
        let parent = nonempty(parent);
        let uris: Vec<String> = uris
            .and_then(|u| serde_json::from_str(&u).ok())
            .unwrap_or_default();
        let cwd = pick_workspace(uris.iter().map(String::as_str));
        batch.sessions.push(SessionObservation {
            provider: Some(Provider::Antigravity),
            session_id: id,
            kind: Some(if parent.is_some() {
                SessionKind::Subagent
            } else {
                SessionKind::Main
            }),
            parent_session_id: parent,
            agent_name: nonempty(agent),
            cwd,
            title: nonempty(title),
            ..Default::default()
        });
    }
    Ok(crate::ScanOutput {
        batch,
        end_offset: db_len(path),
        ctx: serde_json::Value::Null,
    })
}

/// A protobuf `google.protobuf.Timestamp`: 1 seconds, 2 nanos.
fn timestamp(m: &pb::Msg<'_>) -> Option<DateTime<Utc>> {
    let secs = i64::try_from(m.varint(1)?).ok()?;
    let nanos = u32::try_from(m.varint(2).unwrap_or(0)).ok()?;
    Utc.timestamp_opt(secs, nanos).single()
}

/// The conversation's working directory among its workspaces: the first
/// one outside a `.cache` directory (a session can list `~/.cache/uv`
/// before the repository it works in), else the first.
fn pick_workspace<'a>(uris: impl Iterator<Item = &'a str>) -> Option<String> {
    let paths: Vec<String> = uris.filter_map(file_uri_path).collect();
    let cache = |p: &str| p.split('/').any(|c| c == ".cache");
    paths.iter().find(|p| !cache(p)).or(paths.first()).cloned()
}

/// `file:///home/me/my%20repo` → `/home/me/my repo`. Other schemes: `None`.
fn file_uri_path(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(h) = rest
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(h);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    let path = String::from_utf8(out).ok()?;
    let path = path.trim_end_matches('/');
    (!path.is_empty()).then(|| path.to_string())
}

/// A minimal protobuf wire-format reader: enough to pick fields by number.
pub(crate) mod pb {
    /// One encoded message. Accessors return the *first* occurrence of a field.
    #[derive(Clone, Copy)]
    pub struct Msg<'a>(&'a [u8]);

    enum Value<'a> {
        Varint(u64),
        Bytes(&'a [u8]),
        Fixed,
    }

    fn varint(b: &[u8], i: &mut usize) -> Option<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = *b.get(*i)?;
            *i += 1;
            v |= u64::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return Some(v);
            }
        }
        None
    }

    impl<'a> Msg<'a> {
        pub fn new(b: &'a [u8]) -> Self {
            Msg(b)
        }

        /// Fields in order; stops at the first malformed byte.
        fn fields(&self) -> impl Iterator<Item = (u64, Value<'a>)> + 'a {
            let b = self.0;
            let mut i = 0usize;
            std::iter::from_fn(move || {
                if i >= b.len() {
                    return None;
                }
                let key = varint(b, &mut i)?;
                let value = match key & 7 {
                    0 => Value::Varint(varint(b, &mut i)?),
                    1 => {
                        i = i.checked_add(8).filter(|&e| e <= b.len())?;
                        Value::Fixed
                    }
                    2 => {
                        let n = usize::try_from(varint(b, &mut i)?).ok()?;
                        let end = i.checked_add(n).filter(|&e| e <= b.len())?;
                        let v = &b[i..end];
                        i = end;
                        Value::Bytes(v)
                    }
                    5 => {
                        i = i.checked_add(4).filter(|&e| e <= b.len())?;
                        Value::Fixed
                    }
                    _ => return None,
                };
                Some((key >> 3, value))
            })
        }

        pub fn varint(&self, field: u64) -> Option<u64> {
            self.fields().find_map(|(f, v)| match v {
                Value::Varint(x) if f == field => Some(x),
                _ => None,
            })
        }

        pub fn bytes(&self, field: u64) -> Option<&'a [u8]> {
            self.fields().find_map(|(f, v)| match v {
                Value::Bytes(x) if f == field => Some(x),
                _ => None,
            })
        }

        /// Every occurrence of a repeated message field.
        pub fn all_msgs(&self, field: u64) -> impl Iterator<Item = Msg<'a>> + 'a {
            self.fields().filter_map(move |(f, v)| match v {
                Value::Bytes(x) if f == field => Some(Msg(x)),
                _ => None,
            })
        }

        pub fn msg(&self, field: u64) -> Option<Msg<'a>> {
            self.bytes(field).map(Msg)
        }

        pub fn str(&self, field: u64) -> Option<&'a str> {
            self.bytes(field).and_then(|b| std::str::from_utf8(b).ok())
        }
    }

    /// Encoding, for synthetic test fixtures.
    #[cfg(test)]
    pub mod enc {
        fn varint(mut v: u64, out: &mut Vec<u8>) {
            while v >= 0x80 {
                out.push((v as u8) | 0x80);
                v >>= 7;
            }
            out.push(v as u8);
        }
        pub fn uint(field: u64, v: u64) -> Vec<u8> {
            let mut out = Vec::new();
            varint(field << 3, &mut out);
            varint(v, &mut out);
            out
        }
        pub fn bytes(field: u64, v: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            varint((field << 3) | 2, &mut out);
            varint(v.len() as u64, &mut out);
            out.extend_from_slice(v);
            out
        }
        pub fn msg(field: u64, parts: &[Vec<u8>]) -> Vec<u8> {
            bytes(field, &parts.concat())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::pb::enc;
    use super::*;

    const SCHEMA: &str = "
        CREATE TABLE trajectory_meta (trajectory_id text, cascade_id text, trajectory_type integer, source integer, PRIMARY KEY (trajectory_id));
        CREATE TABLE steps (idx integer, step_type integer NOT NULL DEFAULT 0, status integer NOT NULL DEFAULT 0, has_subtrajectory numeric NOT NULL DEFAULT false, metadata blob, error_details blob, permissions blob, task_details blob, render_info blob, step_payload blob, step_format integer NOT NULL DEFAULT 0, PRIMARY KEY (idx));
        CREATE TABLE gen_metadata (idx integer, data blob, size integer NOT NULL DEFAULT 0, PRIMARY KEY (idx));
        CREATE TABLE trajectory_metadata_blob (id text DEFAULT 'main', data blob, PRIMARY KEY (id));
    ";

    fn usage(
        resp: &str,
        model_enum: u64,
        input: u64,
        cached: u64,
        think: u64,
        out: u64,
    ) -> Vec<u8> {
        let mut u = vec![
            enc::uint(1, model_enum),
            enc::uint(2, input),
            enc::uint(3, think + out),
            enc::uint(6, 24),
            enc::bytes(7, resp.as_bytes()),
            enc::uint(9, think),
            enc::uint(10, out),
        ];
        if cached > 0 {
            u.push(enc::uint(5, cached));
        }
        u.concat()
    }

    fn step_md(secs: u64, usage: Option<&[u8]>) -> Vec<u8> {
        let mut md = vec![enc::msg(1, &[enc::uint(1, secs), enc::uint(2, 5)])];
        if let Some(u) = usage {
            md.push(enc::bytes(9, u));
        }
        md.concat()
    }

    fn gen_md(model: &str, usage: &[u8]) -> Vec<u8> {
        enc::msg(1, &[enc::bytes(4, usage), enc::bytes(19, model.as_bytes())])
    }

    fn conversation(dir: &Path) -> (std::path::PathBuf, Connection) {
        let p = dir.join("C1.db");
        let c = Connection::open(&p).unwrap();
        c.execute_batch(SCHEMA).unwrap();
        c.execute("INSERT INTO trajectory_meta VALUES ('T1', 'C1', 4, 17)", [])
            .unwrap();
        let meta = [
            enc::msg(1, &[enc::bytes(1, b"file:///home/me/.cache/uv")]),
            enc::msg(1, &[enc::bytes(1, b"file:///w/my%20repo")]),
            enc::msg(2, &[enc::uint(1, 1_796_000_000)]),
        ]
        .concat();
        c.execute(
            "INSERT INTO trajectory_metadata_blob VALUES ('main', ?1)",
            [meta],
        )
        .unwrap();
        (p, c)
    }

    fn add_step(c: &Connection, idx: i64, ty: i64, status: i64, md: Vec<u8>) {
        c.execute(
            "INSERT OR REPLACE INTO steps (idx, step_type, status, metadata) VALUES (?1, ?2, ?3, ?4)",
            (idx, ty, status, md),
        )
        .unwrap();
    }

    #[test]
    fn generations_become_events_with_models_and_disjoint_buckets() {
        let dir = tempfile::tempdir().unwrap();
        let (p, c) = conversation(dir.path());
        let u1 = usage("R1", 1532, 12954, 0, 45, 169);
        let u2 = usage("R2", 1532, 2253, 12687, 141, 185);
        add_step(&c, 0, 14, 3, step_md(1_796_000_001, None));
        add_step(&c, 1, 15, 3, step_md(1_796_000_002, Some(&u1)));
        add_step(&c, 2, 132, 3, step_md(1_796_000_003, None));
        add_step(&c, 3, 15, 3, step_md(1_796_000_004, Some(&u2)));
        c.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (0, ?1)",
            [gen_md("gemini-4-neon", &u1)],
        )
        .unwrap();

        let out = scan_conversation(&p, serde_json::Value::Null).unwrap();
        assert_eq!(out.batch.events.len(), 2);
        let e = &out.batch.events[1];
        assert_eq!(e.key, "antigravity:C1:R2");
        assert_eq!(e.session_id, "C1");
        // R2 has no gen_metadata row: the model comes from its enum.
        assert_eq!(e.model, "gemini-4-neon");
        assert_eq!(
            (
                e.tokens.input,
                e.tokens.cache_read,
                e.tokens.output,
                e.tokens.reasoning
            ),
            (2253, 12687, 326, 141)
        );
        let s = &out.batch.sessions[0];
        assert_eq!(s.cwd.as_deref(), Some("/w/my repo"));
        assert_eq!(s.first_ts.unwrap().timestamp(), 1_796_000_000);
        assert_eq!(s.last_ts.unwrap().timestamp(), 1_796_000_004);

        // Nothing new: nothing emitted.
        let again = scan_conversation(&p, out.ctx.clone()).unwrap();
        assert!(again.batch.events.is_empty());
    }

    #[test]
    fn metadata_can_arrive_after_a_completed_step() {
        let dir = tempfile::tempdir().unwrap();
        let (p, c) = conversation(dir.path());
        let u = usage("R1", 1427, 100, 0, 0, 10);
        add_step(&c, 0, 15, 3, step_md(1_796_000_001, Some(&u)));
        let out = scan_conversation(&p, serde_json::Value::Null).unwrap();
        assert_eq!(out.batch.events[0].model, "antigravity-model-1427");
        let next = scan_conversation(&p, out.ctx).unwrap();
        assert!(next.batch.events.is_empty());
        c.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (0, ?1)",
            [gen_md("gemini-4-neon", &u)],
        )
        .unwrap();
        let ready = scan_conversation(&p, next.ctx).unwrap();
        assert_eq!(ready.batch.events.len(), 1);
        assert_eq!(ready.batch.events[0].key, out.batch.events[0].key);
        assert_eq!(ready.batch.events[0].model, "gemini-4-neon");
        assert!(
            scan_conversation(&p, ready.ctx)
                .unwrap()
                .batch
                .events
                .is_empty()
        );
    }

    #[test]
    fn a_running_generation_is_read_again_once_it_has_usage() {
        let dir = tempfile::tempdir().unwrap();
        let (p, c) = conversation(dir.path());
        let u1 = usage("R1", 1427, 100, 0, 0, 10);
        add_step(&c, 0, 15, 3, step_md(1_796_000_001, Some(&u1)));
        add_step(&c, 1, 15, 2, step_md(1_796_000_002, None)); // running
        add_step(&c, 2, 15, 8, step_md(1_796_000_003, None)); // ended without usage
        let out = scan_conversation(&p, serde_json::Value::Null).unwrap();
        assert_eq!(out.batch.events.len(), 1);
        assert_eq!(out.batch.events[0].model, "antigravity-model-1427");

        let u2 = usage("R2", 1427, 50, 100, 0, 5);
        add_step(&c, 1, 15, 3, step_md(1_796_000_002, Some(&u2)));
        add_step(&c, 3, 15, 8, step_md(1_796_000_004, None)); // about to complete
        let out2 = scan_conversation(&p, out.ctx).unwrap();
        assert_eq!(out2.batch.events.len(), 1);
        assert_eq!(out2.batch.events[0].key, "antigravity:C1:R2");

        // Status 8 without usage is how every generation looks for a moment
        // before it completes: it is not given up on.
        let u3 = usage("R3", 1427, 70, 0, 0, 7);
        add_step(&c, 3, 15, 3, step_md(1_796_000_004, Some(&u3)));
        add_step(&c, 4, 132, 3, step_md(1_796_000_005, None));
        let out3 = scan_conversation(&p, out2.ctx).unwrap();
        let keys: Vec<_> = out3.batch.events.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(keys, ["antigravity:C1:R3"]);

        // A failed generation (8 for good) stays pending; completed ones do not.
        let ctx: Ctx = serde_json::from_value(out3.ctx.clone()).unwrap();
        assert_eq!(ctx.pending, BTreeSet::from([2]));
        assert_eq!(ctx.next_idx, 4);
        let out4 = scan_conversation(&p, out3.ctx).unwrap();
        assert!(out4.batch.events.is_empty());
    }

    #[test]
    fn a_generation_with_usage_but_not_final_is_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let (p, c) = conversation(dir.path());
        add_step(
            &c,
            0,
            15,
            2,
            step_md(1_796_000_001, Some(&usage("R1", 1, 10, 0, 0, 1))),
        );
        let out = scan_conversation(&p, serde_json::Value::Null).unwrap();
        assert_eq!(out.batch.events[0].tokens.output, 1);
        add_step(
            &c,
            0,
            15,
            3,
            step_md(1_796_000_001, Some(&usage("R1", 1, 10, 0, 0, 9))),
        );
        let out2 = scan_conversation(&p, out.ctx).unwrap();
        assert_eq!(out2.batch.events[0].tokens.output, 9);
        let out3 = scan_conversation(&p, out2.ctx).unwrap();
        assert!(out3.batch.events.is_empty());
    }

    #[test]
    fn summaries_give_titles_workspaces_and_parents() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(SUMMARIES);
        let c = Connection::open(&p).unwrap();
        c.execute_batch(
            "CREATE TABLE conversation_summaries (conversation_id text, title text NOT NULL DEFAULT '', preview text NOT NULL DEFAULT '', workspace_uris text NOT NULL, agent_name text NOT NULL DEFAULT '', parent_conversation_id text NOT NULL DEFAULT '', PRIMARY KEY (conversation_id));
             INSERT INTO conversation_summaries VALUES ('C1', 'Fix the parser', 'SECRET PROMPT', '[\"file:///home/me/.cache/uv\",\"file:///w/repo\"]', '', '');
             INSERT INTO conversation_summaries VALUES ('C2', '', 'SECRET PROMPT', '[]', 'researcher', 'C1');",
        )
        .unwrap();
        let out = scan_summaries(&p).unwrap();
        let s = &out.batch.sessions;
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].title.as_deref(), Some("Fix the parser"));
        assert_eq!(s[0].cwd.as_deref(), Some("/w/repo"));
        assert_eq!(s[0].kind, Some(SessionKind::Main));
        assert_eq!(s[1].kind, Some(SessionKind::Subagent));
        assert_eq!(s[1].parent_session_id.as_deref(), Some("C1"));
        assert_eq!(s[1].agent_name.as_deref(), Some("researcher"));
        assert_eq!(s[1].title, None);
        let json = serde_json::to_string(&out.batch).unwrap();
        assert!(
            !json.contains("SECRET"),
            "previews are prompt text: never kept"
        );
    }
}
