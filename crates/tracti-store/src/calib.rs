//! Queries behind the misc estimate and the cost → plan % calibration:
//! one account's meter readings and its local cost over time.

use crate::{Store, provider_col};
use anyhow::Result;
use rusqlite::params;
use tracti_model::{Provider, QuotaPool};

/// Local costs for one quota pool. Gaps mark timestamps where a reliable
/// rate or pool could not be determined, even when the cost was zero.
#[derive(Default)]
pub struct PoolCosts {
    pub points: Vec<(i64, f64)>,
    pub gaps: Vec<i64>,
}

/// One stored meter reading, as the calibration needs it.
#[derive(Debug, Clone, PartialEq)]
pub struct ReadingRow {
    pub scope: String,
    /// Unix ms.
    pub observed_at: i64,
    pub used_percent: f64,
    /// Unix ms; readings without one (or of a window that has not started,
    /// see [`tracti_model::effective_reset_ms`]) cannot be placed in a window.
    pub resets_at: Option<i64>,
    pub plan: Option<String>,
}

impl Store {
    /// An account's plan-wide and surface readings of one window length
    /// observed at or after `from_ms`, oldest first (all sources and
    /// machines; they read the same server-side meter).
    pub fn account_readings(
        &self,
        provider: Provider,
        account_id: &str,
        window_minutes: u64,
        from_ms: i64,
    ) -> Result<Vec<ReadingRow>> {
        self.pool_readings(provider, account_id, window_minutes, "", from_ms)
    }

    /// Only the requested meter, plus any applicable surface breakdown.
    pub fn pool_readings(
        &self,
        provider: Provider,
        account_id: &str,
        window_minutes: u64,
        scope: &str,
        from_ms: i64,
    ) -> Result<Vec<ReadingRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT scope, observed_at, used_percent, resets_at, plan FROM meter_readings
             WHERE provider = ?1 AND account_id = ?2 AND window_minutes = ?3
               AND (scope = ?5 OR (?5 = '' AND provider = 'claude' AND scope LIKE 'surface:%')) AND observed_at >= ?4
             ORDER BY observed_at, scope",
        )?;
        let rows = stmt.query_map(
            params![
                provider_col(provider),
                account_id,
                window_minutes as i64,
                from_ms,
                scope
            ],
            |r| {
                let (observed_at, used_percent) = (r.get(1)?, r.get(2)?);
                Ok(ReadingRow {
                    scope: r.get(0)?,
                    observed_at,
                    used_percent,
                    resets_at: tracti_model::effective_reset_ms(
                        used_percent,
                        observed_at,
                        r.get(3)?,
                        window_minutes,
                    ),
                    plan: r.get(4)?,
                })
            },
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// When an account's meter of this window length and scope was first
    /// read (Unix ms), if ever.
    pub fn first_reading_ms(
        &self,
        provider: Provider,
        account_id: &str,
        window_minutes: u64,
        scope: &str,
    ) -> Result<Option<i64>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT MIN(observed_at) FROM meter_readings
             WHERE provider = ?1 AND account_id = ?2 AND window_minutes = ?3 AND scope = ?4",
        )?;
        Ok(stmt.query_row(
            params![
                provider_col(provider),
                account_id,
                window_minutes as i64,
                scope
            ],
            |r| r.get(0),
        )?)
    }

    /// An account's API-equivalent cost over time on every machine:
    /// (Unix ms, USD) per distinct event time in `[from_ms, to_ms]`,
    /// oldest first. Unpriced events count as zero.
    pub fn account_cost_series(
        &self,
        provider: Provider,
        account_id: &str,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<Vec<(i64, f64)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT ts, SUM(cost_input + cost_cache_read + cost_cache_write + cost_output + cost_other)
             FROM usage_events
             WHERE provider = ?1 AND account_id = ?2 AND ts >= ?3 AND ts <= ?4
             GROUP BY ts ORDER BY ts",
        )?;
        let rows = stmt.query_map(
            params![provider_col(provider), account_id, from_ms, to_ms],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn pool_costs(
        &self,
        provider: Provider,
        account_id: &str,
        pool: QuotaPool,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<PoolCosts> {
        if provider != Provider::Antigravity {
            return Ok(PoolCosts {
                points: self.account_cost_series(provider, account_id, from_ms, to_ms)?,
                gaps: Vec::new(),
            });
        }
        let mut costs = PoolCosts::default();
        let mut stmt = self.conn.prepare_cached(
            "SELECT ts, model, SUM(cost_input + cost_cache_read + cost_cache_write + cost_output + cost_other), MIN(priced)
             FROM usage_events WHERE provider = ?1 AND account_id = ?2 AND ts >= ?3 AND ts <= ?4
             GROUP BY ts, model ORDER BY ts",
        )?;
        let mut rows = stmt.query(params![provider_col(provider), account_id, from_ms, to_ms])?;
        while let Some(r) = rows.next()? {
            let ts = r.get(0)?;
            match QuotaPool::for_model(provider, r.get_ref(1)?.as_str()?) {
                Some(p) if p != pool => continue,
                None => costs.gaps.push(ts),
                Some(_) => {
                    costs.points.push((ts, r.get(2)?));
                    if !r.get::<_, bool>(3)? {
                        costs.gaps.push(ts);
                    }
                }
            }
        }
        Ok(costs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PricedEvent, ms};
    use chrono::{TimeZone, Utc};
    use tracti_model::{Cost, MeterReading, TokenCounts, UsageEvent};

    #[test]
    fn readings_and_costs_per_account() {
        let mut s = Store::open_in_memory().unwrap();
        let t = |m: i64| {
            Utc.timestamp_millis_opt(1_800_000_000_000 + m * 60_000)
                .unwrap()
        };
        let reading = |acct: &str, scope: &str, min: i64, used: f64| MeterReading {
            provider: Provider::Claude,
            account_id: Some(acct.into()),
            window_minutes: 10080,
            scope: scope.into(),
            used_percent: used,
            resets_at: Some(t(10_000)),
            observed_at: t(min),
            plan: Some("max".into()),
            source: "test".into(),
        };
        let event = |key: &str, acct: &str, min: i64, usd: f64| PricedEvent {
            event: UsageEvent {
                key: key.into(),
                provider: Provider::Claude,
                session_id: "s".into(),
                account_id: Some(acct.into()),
                ts: t(min),
                model: "m".into(),
                tokens: TokenCounts::default(),
            },
            cost: Some(Cost {
                output: usd,
                ..Default::default()
            }),
        };
        s.tx(|tx| {
            tx.insert_meter(&reading("A", "", 0, 1.0), "box")?;
            tx.insert_meter(&reading("A", "surface:chat", 0, 1.0), "box")?;
            tx.insert_meter(&reading("A", "model:x", 0, 1.0), "box")?;
            tx.insert_meter(&reading("A", "", 5, 2.0), "box")?;
            tx.insert_meter(&reading("B", "", 5, 9.0), "box")?;
            tx.seed_events(
                &[
                    event("e1", "A", 1, 1.0),
                    event("e2", "A", 1, 0.5),
                    event("e3", "A", 3, 2.0),
                    event("e4", "B", 3, 7.0),
                ],
                "box",
            )?;
            Ok(())
        })
        .unwrap();

        let r = s.account_readings(Provider::Claude, "A", 10080, 0).unwrap();
        let scopes: Vec<_> = r.iter().map(|r| r.scope.as_str()).collect();
        assert_eq!(scopes, ["", "surface:chat", ""]);
        let first = s
            .first_reading_ms(Provider::Claude, "A", 10080, "")
            .unwrap();
        assert_eq!(first, Some(ms(t(0))));
        assert_eq!(
            s.first_reading_ms(Provider::Claude, "A", 300, "").unwrap(),
            None
        );
        let c = s
            .account_cost_series(Provider::Claude, "A", 0, i64::MAX)
            .unwrap();
        assert_eq!(c.len(), 2);
        assert!((c[0].1 - 1.5).abs() < 1e-9);
        assert!((c[1].1 - 2.0).abs() < 1e-9);
    }
}
