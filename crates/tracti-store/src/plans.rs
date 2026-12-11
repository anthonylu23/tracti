//! Reconstruct subscription periods from the original observations. Reading
//! the existing meter stream also backfills old databases without re-scanning
//! logs, duplicating readings in sync, or guessing when a peer was updated.
use crate::{
    Store, Tx, from_ms, ms, parse_provider,
    sync::{AFTER, Page, pos},
};
use anyhow::Result;
use chrono::{DateTime, Utc};
use rusqlite::params;
use std::collections::BTreeMap;
use tracti_model::{DetectedAccount, PlanObservation, PlanPeriod, Provider, RevPos};

pub(crate) type Histories = BTreeMap<(Provider, String), Vec<PlanPeriod>>;

pub(crate) fn period_at(history: &[PlanPeriod], at: i64) -> Option<&PlanPeriod> {
    history[..history.partition_point(|p| ms(p.since) <= at)].last()
}

fn display(raw: &str) -> String {
    if raw.eq_ignore_ascii_case("prolite") {
        return "Pro Lite".into();
    }
    let mut chars = raw.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

impl Tx<'_> {
    /// Re-reading an unchanged profile must never move a period forward.
    pub fn observe_login(
        &self,
        a: &DetectedAccount,
        machine: &str,
        at: DateTime<Utc>,
    ) -> Result<()> {
        if a.plan.is_none() {
            return Ok(());
        }
        let same: bool = self.tx.query_row(
            "SELECT COALESCE((SELECT plan=?4 AND tier IS ?5 AND source=?6
             FROM plan_observations WHERE provider=?1 AND account_id=?2 AND machine=?3
             ORDER BY observed_at DESC, source DESC, plan DESC LIMIT 1),0)",
            params![
                a.provider.as_str(),
                a.account_id,
                machine,
                a.plan,
                a.tier,
                a.source
            ],
            |r| r.get(0),
        )?;
        if !same {
            self.insert_plan(a, machine, at)?;
        }
        Ok(())
    }

    pub fn insert_plan(&self, a: &DetectedAccount, machine: &str, at: DateTime<Utc>) -> Result<()> {
        if let Some(plan) = a.plan.as_deref().filter(|s| !s.trim().is_empty()) {
            self.tx.execute(
                "INSERT OR IGNORE INTO plan_observations
                (provider,account_id,machine,observed_at,plan,tier,source,rev)
                VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                params![
                    a.provider.as_str(),
                    a.account_id,
                    machine,
                    ms(at),
                    plan,
                    a.tier,
                    a.source,
                    self.rev()?
                ],
            )?;
        }
        Ok(())
    }
}

impl Store {
    pub fn export_plans(
        &self,
        machine: &str,
        after: RevPos,
        limit: usize,
    ) -> Result<Page<PlanObservation>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT t.rev,t.rowid,provider,account_id,plan,tier,source,observed_at
             FROM plan_observations t WHERE machine=?4 AND {AFTER} ORDER BY t.rev,t.rowid LIMIT ?3"
        ))?;
        let rows = stmt.query_map(
            params![after.rev, after.rowid, limit as i64, machine],
            |r| {
                Ok((
                    pos(r, 0)?,
                    PlanObservation {
                        account: DetectedAccount {
                            provider: parse_provider(&r.get::<_, String>(2)?),
                            account_id: r.get(3)?,
                            plan: r.get(4)?,
                            tier: r.get(5)?,
                            source: r.get(6)?,
                        },
                        observed_at: from_ms(r.get(7)?),
                    },
                ))
            },
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub(crate) fn plan_histories(&self) -> Result<Histories> {
        // One reconstruction per committed revision, shared by account,
        // meter, forecast, reset and calibration queries on this connection.
        let rev = self.current_rev()?;
        if let Some((cached, h)) = &*self.plan_cache.borrow()
            && *cached == rev
        {
            return Ok(h.clone());
        }
        // Codex login claims are a fallback only. Claude usage responses
        // echo our own label, so only use those for pre-observation history.
        let mut login = Histories::new();
        let mut stmt = self.conn.prepare_cached(
            "SELECT provider,account_id,observed_at,plan,tier,source,machine FROM plan_observations
             ORDER BY provider,account_id,observed_at,source DESC,machine,plan",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let provider = parse_provider(&r.get::<_, String>(0)?);
            let time = from_ms(r.get(2)?);
            let raw: String = r.get(3)?;
            let period = PlanPeriod {
                plan: if provider == Provider::Codex {
                    display(&raw)
                } else {
                    raw
                },
                tier: r.get(4)?,
                since: time,
                last_observed: time,
                source: r.get(5)?,
                machine: r.get(6)?,
            };
            push(login.entry((provider, r.get(1)?)).or_default(), period);
        }
        let mut histories = Histories::new();
        // codex_api sorts before codex_log. Keep only the first observation
        // at each timestamp, including when several windows change together.
        let mut stmt = self.conn.prepare_cached(
            "SELECT provider,account_id,observed_at,plan,source,machine FROM meter_readings
             WHERE plan IS NOT NULL AND plan != '' AND account_id IS NOT NULL AND scope=''
             ORDER BY provider,account_id,observed_at,source,machine,plan",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let provider = parse_provider(&r.get::<_, String>(0)?);
            let key = (provider, r.get(1)?);
            let time = from_ms(r.get(2)?);
            if provider == Provider::Claude && login.get(&key).is_some_and(|v| v[0].since <= time) {
                continue;
            }
            let raw: String = r.get(3)?;
            let period = PlanPeriod {
                tier: (provider == Provider::Codex).then(|| raw.to_ascii_lowercase()),
                plan: display(&raw),
                since: time,
                last_observed: time,
                source: r.get(4)?,
                machine: r.get(5)?,
            };
            push(histories.entry(key).or_default(), period);
        }
        for (key, periods) in login {
            if key.0 == Provider::Codex && histories.contains_key(&key) {
                continue;
            }
            let history = histories.entry(key).or_default();
            for p in periods {
                push(history, p);
            }
        }
        self.plan_cache.replace(Some((rev, histories.clone())));
        Ok(histories)
    }

    /// First observation of the latest change. The initial observation
    /// alone does not truncate a window that started before tracking.
    pub fn plan_change(&self, provider: Provider, account: &str) -> Result<Option<DateTime<Utc>>> {
        let h = self.plan_history(provider, account)?;
        Ok(h.last().filter(|_| h.len() > 1).map(|p| p.since))
    }

    pub fn plan_history(&self, provider: Provider, account: &str) -> Result<Vec<PlanPeriod>> {
        Ok(self
            .plan_histories()?
            .remove(&(provider, account.to_owned()))
            .unwrap_or_default())
    }
}

fn push(history: &mut Vec<PlanPeriod>, mut p: PlanPeriod) {
    if let Some(last) = history.last_mut() {
        if last.last_observed == p.since {
            return;
        }
        // The effective label includes the multiplier for credential-
        // derived plans (Max 5x, Max 20x). A named profile such as Ultra
        // can have different internal user and organization tier strings.
        if last.plan.eq_ignore_ascii_case(&p.plan) {
            p.since = last.since;
            *last = p;
            return;
        }
    }
    history.push(p);
}
