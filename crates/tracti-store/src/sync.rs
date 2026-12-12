//! Export for machine-to-machine sync: one machine's rows changed after a
//! cursor, in revision order, plus the pull state of each peer.

use crate::{Store, from_ms, ms, parse_method, parse_provider, usage::tokens_at};
use anyhow::Result;
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use tracti_model::{
    AccountSource, DirMapping, MeterReading, Project, RevPos, SessionKind, SessionObservation,
    SyncAccount, SyncCursor, UsageEvent,
};

/// Keyset condition for "after `pos`" on a table aliased `t`.
pub(crate) const AFTER: &str = "(t.rev > ?1 OR (t.rev = ?1 AND t.rowid > ?2))";

pub(crate) fn pos(r: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<RevPos> {
    Ok(RevPos {
        rev: r.get(i)?,
        rowid: r.get(i + 1)?,
    })
}

/// Rows after a cursor; each paired with its position.
pub type Page<T> = Vec<(RevPos, T)>;

fn source(n: i64) -> AccountSource {
    match n {
        1 => AccountSource::Login,
        2 => AccountSource::Session,
        3 => AccountSource::Recorded,
        _ => AccountSource::Legacy,
    }
}

/// What this machine knows about one peer it pulls from.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PeerState {
    /// The SSH destination, as configured.
    pub peer: String,
    /// The machine name the peer reported.
    pub machine: Option<String>,
    /// The peer's database id that `cursor` belongs to.
    pub db_id: Option<String>,
    pub cursor: SyncCursor,
    pub last_attempt: Option<DateTime<Utc>>,
    pub last_pull: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
}

impl Store {
    /// The newest revision written so far.
    pub fn current_rev(&self) -> Result<i64> {
        Ok(self
            .meta_get("rev")?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0))
    }

    /// `machine`'s own rows after `after`.
    pub fn export_events(
        &self,
        machine: &str,
        after: RevPos,
        limit: usize,
    ) -> Result<Page<(UsageEvent, AccountSource)>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT t.rev, t.rowid, t.key, t.provider, t.session_id, t.account_id, t.ts, t.model,
                    t.input, t.cache_read, t.cache_write_short, t.cache_write_long, t.output, t.reasoning, t.web_search, t.account_source
             FROM usage_events t WHERE t.machine = ?4 AND {AFTER} ORDER BY t.rev, t.rowid LIMIT ?3"
        ))?;
        let rows = stmt.query_map(
            params![after.rev, after.rowid, limit as i64, machine],
            |r| {
                Ok((
                    pos(r, 0)?,
                    (
                        UsageEvent {
                            key: r.get(2)?,
                            provider: parse_provider(&r.get::<_, String>(3)?),
                            session_id: r.get(4)?,
                            account_id: r.get(5)?,
                            ts: from_ms(r.get(6)?),
                            model: r.get(7)?,
                            tokens: tokens_at(r, 8)?,
                        },
                        source(r.get(15)?),
                    ),
                ))
            },
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// `machine`'s own rows after `after`.
    pub fn export_sessions(
        &self,
        machine: &str,
        after: RevPos,
        limit: usize,
    ) -> Result<Page<(SessionObservation, AccountSource)>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT t.rev, t.rowid, t.provider, t.session_id, t.kind, t.parent_session_id, t.agent_name, t.account_id,
                    t.cwd, t.git_branch, t.git_remote, t.title, t.first_ts, t.last_ts, t.reported_cost_usd, t.tool_version, t.account_source
             FROM sessions t WHERE t.machine = ?4 AND {AFTER} ORDER BY t.rev, t.rowid LIMIT ?3"
        ))?;
        let rows = stmt.query_map(
            params![after.rev, after.rowid, limit as i64, machine],
            |r| {
                let kind: Option<String> = r.get(4)?;
                Ok((
                    pos(r, 0)?,
                    (
                        SessionObservation {
                            provider: Some(parse_provider(&r.get::<_, String>(2)?)),
                            session_id: r.get(3)?,
                            kind: kind.and_then(|k| {
                                serde_json::from_value::<SessionKind>(serde_json::Value::String(k))
                                    .ok()
                            }),
                            parent_session_id: r.get(5)?,
                            agent_name: r.get(6)?,
                            account_id: r.get(7)?,
                            cwd: r.get(8)?,
                            git_branch: r.get(9)?,
                            git_remote: r.get(10)?,
                            title: r.get(11)?,
                            first_ts: r.get::<_, Option<i64>>(12)?.map(from_ms),
                            last_ts: r.get::<_, Option<i64>>(13)?.map(from_ms),
                            reported_cost_usd: r.get(14)?,
                            tool_version: r.get(15)?,
                        },
                        source(r.get(16)?),
                    ),
                ))
            },
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// `machine`'s own rows after `after`.
    pub fn export_meters(
        &self,
        machine: &str,
        after: RevPos,
        limit: usize,
    ) -> Result<Page<MeterReading>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT t.rev, t.rowid, t.provider, t.account_id, t.window_minutes, t.used_percent, t.resets_at,
                    t.observed_at, t.plan, t.source, t.scope
             FROM meter_readings t WHERE t.machine = ?4 AND {AFTER} ORDER BY t.rev, t.rowid LIMIT ?3"
        ))?;
        let rows = stmt.query_map(
            params![after.rev, after.rowid, limit as i64, machine],
            |r| {
                Ok((
                    pos(r, 0)?,
                    MeterReading {
                        provider: parse_provider(&r.get::<_, String>(2)?),
                        account_id: r.get(3)?,
                        window_minutes: r.get::<_, i64>(4)? as u64,
                        scope: r.get(10)?,
                        used_percent: r.get(5)?,
                        resets_at: r.get::<_, Option<i64>>(6)?.map(from_ms),
                        observed_at: from_ms(r.get(7)?),
                        plan: r.get(8)?,
                        source: r.get(9)?,
                    },
                ))
            },
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// `machine`'s own session launches.
    pub fn export_launches(
        &self,
        machine: &str,
        after: RevPos,
        limit: usize,
    ) -> Result<Page<tracti_model::SessionLaunch>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT t.rev, t.rowid, t.provider, t.session_id, t.started_at, t.source, t.rex_block,
                    t.rex_label, t.rex_session, t.ancestry, t.tags
             FROM session_launches t WHERE t.machine = ?4 AND {AFTER} ORDER BY t.rev, t.rowid LIMIT ?3"
        ))?;
        let rows = stmt.query_map(
            params![after.rev, after.rowid, limit as i64, machine],
            |r| {
                // Columns 2.. are the launch, in `read_launch`'s order.
                let launch = crate::launches::read_launch_at(r, 2)?;
                Ok((pos(r, 0)?, launch))
            },
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Mappings of `machine`'s directories as that machine resolved them.
    pub fn export_mappings(
        &self,
        machine: &str,
        after: RevPos,
        limit: usize,
    ) -> Result<Page<DirMapping>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT t.rev, t.rowid, t.cwd, t.reported_method, p.id, p.name, p.root, p.remote
             FROM project_map t LEFT JOIN projects p ON p.id = t.reported_project_id
             WHERE t.machine = ?4 AND {AFTER} ORDER BY t.rev, t.rowid LIMIT ?3"
        ))?;
        let rows = stmt.query_map(
            params![after.rev, after.rowid, limit as i64, machine],
            |r| {
                let id: Option<String> = r.get(4)?;
                Ok((
                    pos(r, 0)?,
                    DirMapping {
                        cwd: r.get(2)?,
                        method: parse_method(&r.get::<_, String>(3)?),
                        project: match id {
                            Some(id) => Some(Project {
                                id,
                                name: r.get(5)?,
                                root: r.get(6)?,
                                remote: r.get(7)?,
                            }),
                            None => None,
                        },
                    },
                ))
            },
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Every account seen on `machine`, with its plan when it was detected.
    pub fn export_accounts(&self, machine: &str) -> Result<Vec<SyncAccount>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT am.provider, am.account_id, am.detected, a.plan, a.tier, a.source
             FROM account_machines am
             LEFT JOIN plan_observations a ON a.rowid = (
                SELECT rowid FROM plan_observations p WHERE p.provider=am.provider
                AND p.account_id=am.account_id AND p.machine=am.machine
                ORDER BY observed_at DESC, source DESC, plan DESC LIMIT 1)
             WHERE am.machine = ?1 ORDER BY am.provider, am.account_id",
        )?;
        let rows = stmt.query_map([machine], |r| {
            Ok(SyncAccount {
                provider: parse_provider(&r.get::<_, String>(0)?),
                account_id: r.get(1)?,
                detected: r.get(2)?,
                plan: r.get(3)?,
                tier: r.get(4)?,
                source: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn peer_state(&self, peer: &str) -> Result<Option<PeerState>> {
        Ok(self
            .conn
            .query_row(
                "SELECT peer, machine, db_id, cursor, last_attempt, last_pull, last_error
                 FROM peers WHERE peer = ?1",
                [peer],
                |r| {
                    let cursor: String = r.get(3)?;
                    Ok(PeerState {
                        peer: r.get(0)?,
                        machine: r.get(1)?,
                        db_id: r.get(2)?,
                        cursor: serde_json::from_str(&cursor).unwrap_or_default(),
                        last_attempt: r.get::<_, Option<i64>>(4)?.map(from_ms),
                        last_pull: r.get::<_, Option<i64>>(5)?.map(from_ms),
                        last_error: r.get(6)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn set_peer_state(&self, p: &PeerState) -> Result<()> {
        self.conn.execute(
            "INSERT INTO peers(peer, machine, db_id, cursor, last_attempt, last_pull, last_error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(peer) DO UPDATE SET machine = excluded.machine, db_id = excluded.db_id,
               cursor = excluded.cursor, last_attempt = excluded.last_attempt,
               last_pull = excluded.last_pull, last_error = excluded.last_error",
            params![
                p.peer,
                p.machine,
                p.db_id,
                serde_json::to_string(&p.cursor)?,
                p.last_attempt.map(ms),
                p.last_pull.map(ms),
                p.last_error
            ],
        )?;
        Ok(())
    }

    /// Forget a peer's pull state (its cursor, last pull and error). What
    /// was pulled from it stays. Whether there was any.
    pub fn delete_peer_state(&self, peer: &str) -> Result<bool> {
        Ok(self
            .conn
            .execute("DELETE FROM peers WHERE peer = ?1", [peer])?
            > 0)
    }

    /// Every peer this machine has pulled from (or tried to).
    pub fn peer_states(&self) -> Result<Vec<PeerState>> {
        let mut stmt = self.conn.prepare("SELECT peer FROM peers ORDER BY peer")?;
        let peers: Vec<String> = stmt
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        peers
            .iter()
            .filter_map(|p| self.peer_state(p).transpose())
            .collect()
    }
}
