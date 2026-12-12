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

fn lookup(
    conn: &rusqlite::Connection,
    node: &NodeId,
    window: AllocWindow,
) -> Result<Option<AllocationRecord>> {
    Ok(conn
        .prepare_cached(&format!(
            "SELECT {COLS} FROM allocations t WHERE t.node = ?1 AND t.win = ?2"
        ))?
        .query_row(params![node.to_string(), window.as_str()], |r| record(r, 0))
        .optional()?)
}

impl Store {
    /// Every live allocation (deletions omitted), by node then window.
    pub fn allocations(&self) -> Result<Vec<Allocation>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {COLS} FROM allocations t WHERE t.limit_kind IS NOT NULL ORDER BY t.node, t.win"
        ))?;
        let rows = stmt.query_map([], |r| record(r, 0))?;
        let mut out = Vec::new();
        for rec in rows {
            if let Some(a) = rec?.into_live() {
                out.push(a);
            }
        }
        Ok(out)
    }

    /// One live allocation.
    pub fn allocation(&self, node: &NodeId, window: AllocWindow) -> Result<Option<Allocation>> {
        Ok(lookup(&self.conn, node, window)?.and_then(AllocationRecord::into_live))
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
    /// Serialize a local edit with the previous value (including tombstones).
    /// A missing result means there was no live allocation to remove.
    pub fn edit_allocation(&self, mut edit: AllocationRecord) -> Result<Option<AllocationRecord>> {
        let previous = lookup(self.conn(), &edit.node, edit.window)?;
        if edit.limit.is_none() && previous.as_ref().is_none_or(|r| r.limit.is_none()) {
            return Ok(None);
        }
        // Both the ordering comparison and the returned acknowledgment must
        // use the same millisecond resolution as the stored/synced edit.
        edit.updated_at = from_ms(ms(edit.updated_at));
        if let Some(old) = previous {
            if old.updated_at >= edit.updated_at {
                edit.updated_at = old
                    .updated_at
                    .checked_add_signed(chrono::Duration::milliseconds(1))
                    .ok_or_else(|| anyhow!("allocation timestamp out of range"))?;
            }
            if edit.limit.is_some() && old.limit.is_some() && edit.note.is_none() {
                edit.note = old.note;
            }
        }
        edit.note = edit.note.filter(|n| !n.trim().is_empty());
        anyhow::ensure!(
            self.merge_allocation(&edit)?,
            "allocation edit was not applied"
        );
        Ok(Some(edit))
    }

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
