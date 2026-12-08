//! Session launches (`session_launches`, `launch_tags`): captured by
//! `tracti hook session-start`, synchronized like usage rows (each machine
//! exports its own).
//!
//! Usage at time `t` of session `S` belongs to the *launch in effect*: the
//! latest launch of `S` at or before `t`, else `S`'s earliest launch; a
//! session without launches (a subagent, or one started before the hook
//! was installed) uses its root session's launch in effect.

use crate::{Store, Tx, from_ms, ms, parse_provider, provider_col};
use anyhow::Result;
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use std::collections::HashMap;
use tracti_model::{PaneInfo, Provider, SessionLaunch};

impl Tx<'_> {
    /// Insert a launch (idempotent: a repeat of the same key is ignored).
    pub fn insert_launch(&self, l: &SessionLaunch, machine: &str) -> Result<()> {
        let n = self
            .tx
            .prepare_cached(
                "INSERT OR IGNORE INTO session_launches(provider, session_id, started_at, source,
                   rex_block, rex_label, rex_session, ancestry, tags, machine, rev)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )?
            .execute(params![
                provider_col(l.provider),
                l.session_id,
                ms(l.started_at),
                l.source,
                l.rex_block,
                l.rex_label,
                l.rex_session,
                serde_json::to_string(&l.ancestry)?,
                serde_json::to_string(&l.tags)?,
                machine,
                self.rev()?,
            ])?;
        if n > 0 {
            let mut st = self.tx.prepare_cached(
                "INSERT OR IGNORE INTO launch_tags(provider, session_id, started_at, tag)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for t in &l.tags {
                st.execute(params![
                    provider_col(l.provider),
                    l.session_id,
                    ms(l.started_at),
                    t
                ])?;
            }
        }
        Ok(())
    }
}

impl Store {
    /// A session's launches, oldest first.
    pub fn launches_of(&self, provider: Provider, session_id: &str) -> Result<Vec<SessionLaunch>> {
        let mut st = self.conn.prepare_cached(
            "SELECT provider, session_id, started_at, source, rex_block, rex_label, rex_session,
                    ancestry, tags
             FROM session_launches WHERE provider = ?1 AND session_id = ?2 ORDER BY started_at",
        )?;
        let rows = st.query_map(params![provider_col(provider), session_id], |r| {
            read_launch_at(r, 0)
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Every launch, by session, oldest first.
    pub fn all_launches(&self) -> Result<HashMap<(Provider, String), Vec<SessionLaunch>>> {
        let mut st = self.conn.prepare_cached(
            "SELECT provider, session_id, started_at, source, rex_block, rex_label, rex_session,
                    ancestry, tags
             FROM session_launches ORDER BY started_at",
        )?;
        let mut out: HashMap<(Provider, String), Vec<SessionLaunch>> = HashMap::new();
        for l in st.query_map([], |r| read_launch_at(r, 0))? {
            let l = l?;
            out.entry((l.provider, l.session_id.clone()))
                .or_default()
                .push(l);
        }
        Ok(out)
    }

    /// The launch in effect for `session_id` at `at`: its latest launch at
    /// or before `at`, else its earliest; for a session without launches,
    /// its root session's (see the module docs).
    pub fn launch_in_effect(
        &self,
        provider: Provider,
        session_id: &str,
        at: DateTime<Utc>,
    ) -> Result<Option<SessionLaunch>> {
        let mut launches = self.launches_of(provider, session_id)?;
        if launches.is_empty() {
            let root: Option<String> = self
                .conn
                .query_row(
                    "SELECT root_session_id FROM sessions WHERE provider = ?1 AND session_id = ?2",
                    params![provider_col(provider), session_id],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            if let Some(root) = root {
                launches = self.launches_of(provider, &root)?;
            }
        }
        let i = launches
            .iter()
            .rposition(|l| l.started_at <= at)
            .unwrap_or(0);
        Ok((i < launches.len()).then(|| launches.swap_remove(i)))
    }

    /// Every Rex pane seen in launches, with its newest label and Rex
    /// session, newest first.
    pub fn panes(&self) -> Result<Vec<PaneInfo>> {
        let mut st = self.conn.prepare_cached(
            "SELECT rex_block, rex_label, rex_session, started_at FROM session_launches
             WHERE rex_block IS NOT NULL AND rex_block != '' ORDER BY started_at",
        )?;
        let mut by_block: HashMap<String, PaneInfo> = HashMap::new();
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                from_ms(r.get(3)?),
            ))
        })?;
        for row in rows {
            let (block, label, rex_session, at) = row?;
            let p = by_block.entry(block.clone()).or_insert(PaneInfo {
                block,
                label: None,
                rex_session: None,
                last_launch: at,
            });
            p.last_launch = at;
            if label.as_deref().is_some_and(|l| !l.is_empty()) {
                p.label = label;
            }
            if rex_session.as_deref().is_some_and(|l| !l.is_empty()) {
                p.rex_session = rex_session;
            }
        }
        let mut v: Vec<PaneInfo> = by_block.into_values().collect();
        v.sort_by(|a, b| {
            b.last_launch
                .cmp(&a.last_launch)
                .then(a.block.cmp(&b.block))
        });
        Ok(v)
    }
}

/// Read a launch from columns `provider, session_id, started_at, source,
/// rex_block, rex_label, rex_session, ancestry, tags`, starting at `o`.
pub fn read_launch_at(r: &rusqlite::Row<'_>, o: usize) -> rusqlite::Result<SessionLaunch> {
    let json = |i: usize| -> rusqlite::Result<Vec<String>> {
        let s: String = r.get(o + i)?;
        Ok(serde_json::from_str(&s).unwrap_or_default())
    };
    Ok(SessionLaunch {
        provider: parse_provider(&r.get::<_, String>(o)?),
        session_id: r.get(o + 1)?,
        started_at: from_ms(r.get(o + 2)?),
        source: r.get(o + 3)?,
        rex_block: r.get(o + 4)?,
        rex_label: r.get(o + 5)?,
        rex_session: r.get(o + 6)?,
        ancestry: json(7)?,
        tags: json(8)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn launch(at: &str, tags: &[&str]) -> SessionLaunch {
        SessionLaunch {
            provider: Provider::Claude,
            session_id: "s1".into(),
            started_at: at.parse::<DateTime<Utc>>().unwrap(),
            source: Some("startup".into()),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            rex_block: Some("block:1".into()),
            rex_label: Some("cc:x".into()),
            rex_session: None,
            ancestry: vec!["bash".into(), "rex".into()],
        }
    }

    #[test]
    fn launches_are_idempotent_and_keep_tags() {
        let mut s = Store::open_in_memory().unwrap();
        let a = launch("2026-12-06T12:00:00Z", &["team/lane-3", "exp"]);
        let b = launch("2026-12-06T13:00:00Z", &[]);
        s.tx(|tx| {
            tx.insert_launch(&a, "m1")?;
            tx.insert_launch(&a, "m1")?;
            tx.insert_launch(&b, "m1")
        })
        .unwrap();
        assert_eq!(s.launches_of(Provider::Claude, "s1").unwrap(), vec![a, b]);
        let n: i64 = s
            .conn
            .query_row("SELECT COUNT(*) FROM launch_tags", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2);
    }
}
