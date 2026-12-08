//! Allocations: optional limits on usage-tree nodes, synchronized between
//! machines. The latest edit of a (node, window) wins (`updated_at`, then
//! `updated_on` as a tie-break), wherever it arrives from; a deletion is a
//! row whose `limit_kind` is NULL, so it also wins over older copies.

use crate::sync::{AFTER, Page, pos};
use crate::{Store, Tx, from_ms, ms};
use anyhow::{Result, anyhow};
use rusqlite::{OptionalExtension, params};
use tracti_model::{AllocWindow, Allocation, AllocationRecord, Limit, NodeId, Provider, RevPos};

fn limit_cols(l: Option<Limit>) -> (Option<&'static str>, Option<f64>) {
    match l {
        Some(Limit::Usd(v)) => (Some("usd"), Some(v)),
        Some(Limit::Percent(v)) => (Some("percent"), Some(v)),
        None => (None, None),
    }
}

fn limit_from(kind: Option<String>, amount: Option<f64>) -> Option<Limit> {
    match (kind.as_deref(), amount) {
        (Some("usd"), Some(v)) => Some(Limit::Usd(v)),
        (Some("percent"), Some(v)) => Some(Limit::Percent(v)),
        _ => None,
    }
}

fn record(r: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<AllocationRecord> {
    let node: String = r.get(i)?;
    let win: String = r.get(i + 1)?;
    let bad = |e: String| {
        rusqlite::Error::FromSqlConversionFailure(i, rusqlite::types::Type::Text, e.into())
    };
    Ok(AllocationRecord {
        node: node.parse::<NodeId>().map_err(|e| bad(e.to_string()))?,
        window: win.parse::<AllocWindow>().map_err(bad)?,
        limit: limit_from(r.get(i + 2)?, r.get(i + 3)?),
        note: r.get(i + 4)?,
        updated_at: from_ms(r.get(i + 5)?),
        updated_on: r.get(i + 6)?,
    })
}

const COLS: &str = "t.node, t.win, t.limit_kind, t.amount, t.note, t.updated_at, t.updated_on";

impl Store {
    /// Every live allocation (deletions omitted), by node then window.
    pub fn allocations(&self) -> Result<Vec<Allocation>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {COLS} FROM allocations t WHERE t.limit_kind IS NOT NULL ORDER BY t.node, t.win"
        ))?;
        let rows = stmt.query_map([], |r| record(r, 0))?;
        let mut out = Vec::new();
        for rec in rows {
            let rec = rec?;
            if let Some(limit) = rec.limit {
                out.push(Allocation {
                    node: rec.node,
                    window: rec.window,
                    limit,
                    note: rec.note,
                    updated_at: rec.updated_at,
                    updated_on: rec.updated_on,
                });
            }
        }
        Ok(out)
    }

    /// One live allocation.
    pub fn allocation(&self, node: &NodeId, window: AllocWindow) -> Result<Option<Allocation>> {
        Ok(self
            .allocations()?
            .into_iter()
            .find(|a| &a.node == node && a.window == window))
    }

    /// A session's ancestors, nearest first (parent, grandparent, …), as far
    /// as the lineage is stored. A parent whose own row is missing ends the
    /// list (it is included: its id is known).
    pub fn session_ancestors(&self, provider: Provider, session_id: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT parent_session_id FROM sessions WHERE provider = ?1 AND session_id = ?2",
        )?;
        let mut out: Vec<String> = Vec::new();
        let mut cur = session_id.to_string();
        // Lineage deeper than this is treated as corrupt (e.g. a parent cycle).
        for _ in 0..64 {
            let parent: Option<String> = stmt
                .query_row(params![crate::provider_col(provider), cur], |r| r.get(0))
                .optional()?
                .flatten();
            match parent {
                Some(p) if p != session_id && !out.contains(&p) => {
                    out.push(p.clone());
                    cur = p;
                }
                _ => break,
            }
        }
        Ok(out)
    }

    /// Allocation rows (deletions included) written after `after`, from any
    /// machine: unlike usage, allocations are passed on, since the latest
    /// edit wins wherever it arrives.
    pub fn export_allocations(
        &self,
        after: RevPos,
        limit: usize,
    ) -> Result<Page<AllocationRecord>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT t.rev, t.rowid, {COLS} FROM allocations t WHERE {AFTER} ORDER BY t.rev, t.rowid LIMIT ?3"
        ))?;
        let rows = stmt.query_map(params![after.rev, after.rowid, limit as i64], |r| {
            Ok((pos(r, 0)?, record(r, 2)?))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}

impl Tx<'_> {
    /// Store an allocation edit if it is newer than what is stored.
    /// Returns whether anything changed (re-applying a record is a no-op).
    pub fn merge_allocation(&self, rec: &AllocationRecord) -> Result<bool> {
        if let Some(Limit::Usd(v) | Limit::Percent(v)) = rec.limit
            && (!v.is_finite() || v < 0.0)
        {
            return Err(anyhow!("allocation limit must be a non-negative number"));
        }
        let (kind, amount) = limit_cols(rec.limit);
        let n = self.conn().execute(
            "INSERT INTO allocations(node, win, limit_kind, amount, note, updated_at, updated_on, rev)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(node, win) DO UPDATE SET
                limit_kind = excluded.limit_kind, amount = excluded.amount, note = excluded.note,
                updated_at = excluded.updated_at, updated_on = excluded.updated_on, rev = excluded.rev
             WHERE excluded.updated_at > allocations.updated_at
                OR (excluded.updated_at = allocations.updated_at AND excluded.updated_on > allocations.updated_on)",
            params![
                rec.node.to_string(),
                rec.window.as_str(),
                kind,
                amount,
                rec.note,
                ms(rec.updated_at),
                rec.updated_on,
                self.rev()?,
            ],
        )?;
        Ok(n > 0)
    }
}
